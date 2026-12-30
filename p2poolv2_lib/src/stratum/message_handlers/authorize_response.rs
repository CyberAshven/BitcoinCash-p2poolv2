// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::config::{BitcoinCashNetwork, Chain};
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
use crate::stratum::parse_password::{
    donation_percent, join_login_options, log_unknown_options, resolve_miner_donation,
    resolve_miner_payout_level, split_user_identity,
};
use crate::stratum::share_address::{resolve_cash_share, resolve_share_address};
use crate::stratum::{
    difficulty_adjuster::DifficultyAdjusterTrait,
    error::{Error, StratumErrorCode},
    messages::{Id, Message, Response, SetDifficultyNotification, SimpleRequest},
    parse_password::parse_password,
    server::StratumContext,
    session::Session,
    validate_username,
};
use p2poolv2_wallet::share_owner::ShareOwner;
use tracing::debug;

/// Register user in the store and update session with their IDs
async fn register_user<D: DifficultyAdjusterTrait>(
    session: &mut Session<D>,
    btcaddress: &str,
    chain_store_handle: ChainStoreHandle,
) -> Result<(), Error> {
    // Store user and get user_id
    let user_id = chain_store_handle
        .add_user(btcaddress.to_string())
        .await
        .map_err(|e| Error::AuthorizationFailure(format!("Failed to store user: {e}")))?;

    session.user_id = Some(user_id);

    Ok(())
}

/// Send an authorization error, disconnecting on a repeat offence.
///
/// Returning `Err` here instead would close the socket without writing anything
/// (see the message loop in `stratum::server`), leaving the miner with an
/// unexplained disconnect and nothing to diagnose. So the first attempt gets a
/// message and the second, still wrong, drops the connection.
fn reject_authorize<'a, D: DifficultyAdjusterTrait>(
    session: &mut Session<D>,
    id: Option<Id>,
    reason: String,
) -> Result<Vec<Message<'a>>, Error> {
    if session.auth_failed_once {
        return Err(Error::AuthorizationFailure(format!(
            "Second miner address failure. Disconnecting. {reason}"
        )));
    }
    session.auth_failed_once = true;
    debug!("Rejecting authorize: {reason}");
    Ok(vec![Message::Response(
        Response::new_error(id, StratumErrorCode::UnauthorizedWorker).with_message(reason),
    )])
}

/// Handle the "mining.authorize" message
/// This function is called when a miner authorizes itself to the Stratum server.
/// It sends a response with the authorization status.
/// The function accepts a mutable reference to a `Session` object, which informs the responses.
/// The session is also updated in response to received messages, if required.
///
/// Some broken implementations of the Stratum protocol send the "mining.authorize" message before "mining.subscribe".
/// We support this by not checking if the session is subscribed before authorizing.
pub(crate) async fn handle_authorize<'a, D: DifficultyAdjusterTrait>(
    message: SimpleRequest<'a>,
    session: &mut Session<D>,
    ctx: StratumContext,
) -> Result<Vec<Message<'a>>, Error> {
    debug!("Handling mining.authorize message");
    if session.username.is_some() {
        debug!("Client already authorized. No response sent.");
        return Err(Error::AuthorizationFailure(
            "Already authorized".to_string(),
        ));
    }
    let username = match message.params.first().and_then(|p| p.clone()) {
        Some(name) => name,
        None => {
            return Ok(vec![Message::Response(
                Response::new_error(message.id, StratumErrorCode::UnauthorizedWorker)
                    .with_message("Empty username".to_string()),
            )]);
        }
    };
    // A username may carry options after a comma, as an SV2 identity does:
    // `bitcoincash:q...rig1,donation=0.5`.
    let (account, username_options) = split_user_identity(&username);
    let parsed_username = match validate_username::validate_for_chain(
        account,
        ctx.validate_addresses,
        ctx.network,
        ctx.share_chain,
        ctx.bch_share_network
            .map(BitcoinCashNetwork::from_share_network),
    ) {
        Ok(validated) => validated,
        Err(_e) => {
            if !session.auth_failed_once {
                session.auth_failed_once = true;
                return Ok(vec![Message::Response(
                    Response::new_error(message.id, StratumErrorCode::UnauthorizedWorker)
                        .with_message("Invalid username".to_string()),
                )]);
            } else {
                return Err(Error::AuthorizationFailure(
                    "Second invalid username. Disconnecting.".to_string(),
                ));
            }
        }
    };

    // Parse once; the username's options and the password carry the
    // difficulty hint, the share chain address and the donation. Resolve them
    // before authorizing the session so an invalid value leaves the miner
    // able to correct and retry. Keys P2Pool does not read are ignored.
    let password = message
        .params
        .get(1)
        .and_then(|parameter| parameter.clone());
    let options = join_login_options(username_options, password.as_deref());
    if let Some(options) = &options {
        log_unknown_options(options);
    }
    let parsed_password = options.as_deref().map(parse_password);
    let donation = match resolve_miner_donation(options.as_deref(), ctx.share_chain, ctx.mode) {
        Ok(donation) => donation,
        Err(reason) => return reject_authorize(session, message.id, reason),
    };
    let payout_level =
        match resolve_miner_payout_level(options.as_deref(), ctx.share_chain, ctx.mode) {
            Ok(payout_level) => payout_level,
            Err(reason) => return reject_authorize(session, message.id, reason),
        };

    let (miner_address, share_owner) = match ctx.share_chain {
        Chain::Bitcoin => {
            let supplied_address = parsed_password
                .as_ref()
                .and_then(|parsed| parsed.miner_address.as_ref());
            match resolve_share_address(ctx.miner_address, supplied_address, ctx.network, ctx.mode)
            {
                Ok(address) => {
                    let owner =
                        address.map(|address| ShareOwner::Taproot(address.witness_program()));
                    (address, owner)
                }
                Err(reason) => return reject_authorize(session, message.id, reason),
            }
        }
        Chain::BitcoinCash => {
            let network = match ctx.bch_share_network {
                Some(network) => network,
                None => {
                    return reject_authorize(
                        session,
                        message.id,
                        "Bitcoin Cash share addresses need a network".to_string(),
                    );
                }
            };
            match resolve_cash_share(
                ctx.cash_share,
                options.as_deref(),
                parsed_username.parsed_address.as_ref(),
                network,
                ctx.mode,
            ) {
                Ok(owner) => (None, owner),
                Err(reason) => return reject_authorize(session, message.id, reason),
            }
        }
    };

    if let Some(basis_points) = donation {
        debug!(
            "{account} mines with a {} P2Pool donation",
            donation_percent(basis_points)
        );
    }
    session.username = Some(account.to_string());
    session.btcaddress = Some(parsed_username.user_key.to_string());
    session.parsed_address = parsed_username.parsed_address;
    session.workername = parsed_username
        .worker_name
        .map(|worker_name| worker_name.to_string());
    session.password = password;
    session.miner_address = miner_address;
    session.share_owner = share_owner;
    session.donation = donation;
    session.payout_level = payout_level;

    // Register user in the store
    register_user(session, &parsed_username.user_key, ctx.chain_store_handle).await?;

    match ctx
        .metrics
        .increment_worker_count(
            session.btcaddress.clone().unwrap_or_default(),
            session.workername.clone().unwrap_or_default(),
        )
        .await
    {
        Ok(_) => {}
        Err(error) => {
            tracing::error!("Failed to send increment worker count message: {}", error);
        }
    };

    let start_difficulty = match parsed_password.and_then(|parsed| parsed.difficulty) {
        Some(requested_difficulty) => {
            let constrained = session
                .difficulty_adjuster
                .apply_difficulty_constraints(requested_difficulty, Some(requested_difficulty));
            debug!(
                "Password difficulty override: requested={}, constrained={}",
                requested_difficulty, constrained
            );
            session.difficulty_from_password = true;
            constrained
        }
        None => {
            session.difficulty_from_password = false;
            ctx.start_difficulty
        }
    };

    session
        .difficulty_adjuster
        .set_current_difficulty(start_difficulty);
    // After authorization, the connection handler will pick up the current
    // prepared template from the watch channel and send the first notify.
    // We set a flag so handle_connection knows to send the initial notify.
    session.needs_first_notify = true;

    Ok(vec![
        Message::Response(Response::new_ok(message.id, serde_json::json!(true))),
        Message::SetDifficulty(SetDifficultyNotification::new(start_difficulty)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::stats::metrics;
    use crate::stratum::block_submit::FoundBlockSubmitter;
    use crate::stratum::difficulty_adjuster::DifficultyAdjuster;
    use crate::stratum::message_handlers::suggest_difficulty::handle_suggest_difficulty;
    use crate::stratum::messages::{Id, SuggestDifficulty};
    use crate::stratum::server::PoolMode;
    use crate::stratum::server::StratumContext;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::make_test_share_address;
    use crate::test_utils::setup_test_chain_store_handle;
    use bitcoindrpc::BitcoindRpcClient;
    use bitcoindrpc::test_utils::setup_mock_bitcoin_rpc;
    use p2poolv2_config::DEFAULT_VERSION_MASK;
    use std::borrow::Cow;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn test_handle_authorize_first_time() {
        // Setup
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("x".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Execute
        let message = handle_authorize(request, &mut session, ctx).await.unwrap();

        let (subscribe_response, difficulty_notification) = match &message[..] {
            [
                Message::Response(response),
                Message::SetDifficulty(difficulty_notification),
            ] => (response, difficulty_notification),
            _ => panic!("Expected a Response message"),
        };

        // Verify
        assert_eq!(subscribe_response.id, Some(Id::Number(12345)));
        assert!(subscribe_response.error.is_none());
        assert!(subscribe_response.result.is_some());
        assert_eq!(
            subscribe_response.result.as_ref().unwrap(),
            &serde_json::Value::Bool(true)
        );
        assert_eq!(
            session.username,
            Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string())
        );
        assert_eq!(
            session.btcaddress.unwrap(),
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"
        );
        assert_eq!(session.password, Some("x".to_string()));

        // Check that user_id was stored in session
        assert!(session.user_id.is_some(), "user_id should be set");
        assert!(session.user_id.is_some());

        // Verify the session's needs_first_notify flag was set
        assert!(
            session.needs_first_notify,
            "needs_first_notify should be set after authorization"
        );

        // Check difficulty notification
        assert_eq!(
            difficulty_notification.method, "mining.set_difficulty",
            "Expected method to be 'mining.set_difficulty'"
        );
        assert_eq!(
            difficulty_notification.params[0], 1000,
            "Expected difficulty notification to match pool minimum difficulty"
        );
    }

    #[tokio::test]
    async fn test_handle_authorize_already_authorized() {
        // Setup
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        session.username = Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string());
        let request = SimpleRequest::new_authorize(
            12345,
            "worker1".to_string(),
            Some("password".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let tracker_handle = start_tracker_actor();
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Execute
        let message = handle_authorize(request, &mut session, ctx).await;

        // Verify
        assert!(message.is_err());
        assert_eq!(
            session.username,
            Some("tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string())
        );
        assert!(session.password.is_none());
    }

    #[tokio::test]
    async fn test_register_user() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let btcaddress = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

        // Execute
        let result = register_user(&mut session, btcaddress, chain_store_handle.clone()).await;

        // Verify
        assert!(result.is_ok(), "register_user should succeed");
        assert!(session.user_id.is_some(), "user_id should be set");

        // Verify user were stored correctly
        let user_id = session.user_id.unwrap();

        // Verify user can be retrieved
        let btcaddresses = chain_store_handle
            .get_btcaddresses_for_user_ids(&[user_id])
            .unwrap();
        assert_eq!(btcaddresses.len(), 1);
        assert_eq!(btcaddresses[0].1, btcaddress);
    }

    #[tokio::test]
    async fn test_register_same_user_twice() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let mut session1 = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let mut session2 = Session::<DifficultyAdjuster>::new(2, 2, None, DEFAULT_VERSION_MASK);
        let btcaddress = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

        // Execute - register the same user twice
        let result1 = register_user(&mut session1, btcaddress, chain_store_handle.clone()).await;
        let result2 = register_user(&mut session2, btcaddress, chain_store_handle).await;

        // Verify
        assert!(result1.is_ok(), "First registration should succeed");
        assert!(result2.is_ok(), "Second registration should succeed");

        // Both sessions should have the same user_id
        assert_eq!(
            session1.user_id, session2.user_id,
            "Same user should get the same user_id"
        );
    }

    #[tokio::test]
    async fn test_register_user_multiple_users() {
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let mut session1 = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let mut session2 = Session::<DifficultyAdjuster>::new(2, 2, None, DEFAULT_VERSION_MASK);
        let btcaddress1 = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";
        let btcaddress2 = "tb1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q0sl5k7";

        // Execute - register two different users
        let result1 = register_user(&mut session1, btcaddress1, chain_store_handle.clone()).await;
        let result2 = register_user(&mut session2, btcaddress2, chain_store_handle).await;

        // Verify
        assert!(result1.is_ok(), "First registration should succeed");
        assert!(result2.is_ok(), "Second registration should succeed");

        // Different users should get different user_ids
        assert!(
            session1.user_id.is_some(),
            "First session should have user_id"
        );
        assert!(
            session2.user_id.is_some(),
            "Second session should have user_id"
        );
        assert_ne!(
            session1.user_id, session2.user_id,
            "Different users should get different user_ids"
        );
    }

    #[tokio::test]
    async fn test_handle_authorize_invalid_username_first_attempt() {
        // Setup
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            "invalid_address_format".to_string(),
            Some("x".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let tracker_handle = start_tracker_actor();
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Execute
        let result = handle_authorize(request, &mut session, ctx).await;

        // Verify - first invalid username should return Ok with error response
        assert!(
            result.is_ok(),
            "First invalid username should return Ok with error response"
        );
        let messages = result.unwrap();
        assert_eq!(messages.len(), 1, "Should return one message");
        match &messages[0] {
            Message::Response(response) => {
                assert!(response.error.is_some(), "Response should have an error");
                let error = response.error.as_ref().unwrap();
                assert_eq!(error.code, 24, "Error code should be 24");
                assert_eq!(
                    error.message, "Invalid username",
                    "Error message should be 'Invalid username'"
                );
            }
            _ => panic!("Expected Response message"),
        }

        // Session should mark auth_failed_once as true
        assert!(
            session.auth_failed_once,
            "auth_failed_once should be set to true after first invalid username"
        );

        // Session should not be updated with user data
        assert!(
            session.username.is_none(),
            "Username should not be set for invalid address"
        );
        assert!(
            session.btcaddress.is_none(),
            "BTC address should not be set for invalid address"
        );
        assert!(
            session.workername.is_none(),
            "Worker name should not be set for invalid address"
        );
        assert!(
            session.password.is_none(),
            "Password should not be set for invalid address"
        );

        // Check that user_id and worker_id remain None
        assert!(
            session.user_id.is_none(),
            "user_id should remain None for invalid username"
        );
        assert!(
            session.worker_id.is_none(),
            "worker_id should remain None for invalid username"
        );
    }

    #[tokio::test]
    async fn test_handle_authorize_with_password_difficulty_override() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("d=500".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let messages = handle_authorize(request, &mut session, ctx).await.unwrap();

        assert_eq!(session.password, Some("d=500".to_string()));
        assert_eq!(
            session.difficulty_adjuster.get_current_difficulty(),
            500,
            "Difficulty should be overridden to 500 from password"
        );

        if let Message::SetDifficulty(notification) = &messages[1] {
            assert_eq!(
                notification.params[0], 500,
                "SetDifficulty notification should use password difficulty"
            );
        } else {
            panic!("Expected SetDifficulty message");
        }
    }

    #[tokio::test]
    async fn test_suggest_difficulty_after_authorize_keeps_password_difficulty() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("d=500000".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 125000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        //* Authorize with d=500000, then simulate firmware (e.g. Whatsminer)
        //* sending its own mining.suggest_difficulty right after authorize.
        handle_authorize(request, &mut session, ctx).await.unwrap();
        let suggest = SuggestDifficulty {
            id: Some(Id::Number(12346)),
            method: "mining.suggest_difficulty".into(),
            params: Cow::Owned(vec![16384]),
        };
        let messages = handle_suggest_difficulty(suggest, &mut session)
            .await
            .unwrap();

        //* The password difficulty survives and is what the miner is told.
        assert_eq!(
            session.difficulty_adjuster.get_current_difficulty(),
            500000,
            "Password difficulty should not be overridden by suggest_difficulty"
        );
        assert_eq!(session.suggested_difficulty, Some(16384));
        if let Message::SetDifficulty(notification) = &messages[0] {
            assert_eq!(notification.params[0], 500000);
        } else {
            panic!("Expected SetDifficulty message");
        }
    }

    #[tokio::test]
    async fn test_handle_authorize_password_difficulty_respects_minimum() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 100, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx".to_string(),
            Some("d=50".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 100,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let messages = handle_authorize(request, &mut session, ctx).await.unwrap();

        assert_eq!(
            session.difficulty_adjuster.get_current_difficulty(),
            100,
            "Difficulty should be clamped to pool minimum of 100"
        );

        if let Message::SetDifficulty(notification) = &messages[1] {
            assert_eq!(
                notification.params[0], 100,
                "SetDifficulty notification should use clamped difficulty"
            );
        } else {
            panic!("Expected SetDifficulty message");
        }
    }

    #[tokio::test]
    async fn test_handle_authorize_invalid_username_second_attempt() {
        // Setup - session with auth_failed_once already true
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        session.auth_failed_once = true;
        let request = SimpleRequest::new_authorize(
            12345,
            "invalid_address_format".to_string(),
            Some("x".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let tracker_handle = start_tracker_actor();
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();

        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: Some(2),
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        // Execute
        let result = handle_authorize(request, &mut session, ctx).await;

        // Verify - second invalid username should return Err
        assert!(result.is_err(), "Second invalid username should return Err");
        if let Err(Error::AuthorizationFailure(msg)) = result {
            assert!(
                msg.contains("Second invalid username"),
                "Expected error message to mention second invalid username"
            );
        } else {
            panic!("Expected AuthorizationFailure error");
        }

        // Session should not be updated with user data
        assert!(
            session.username.is_none(),
            "Username should not be set for invalid address"
        );
        assert!(
            session.btcaddress.is_none(),
            "BTC address should not be set for invalid address"
        );
    }

    #[tokio::test]
    async fn test_handle_authorize_empty_params_returns_error_not_panic() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest {
            id: Some(Id::Number(1)),
            method: std::borrow::Cow::Owned("mining.authorize".to_string()),
            params: std::borrow::Cow::Owned(vec![]),
        };
        let (emissions_tx, _) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let tracker_handle = start_tracker_actor();
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(make_test_share_address(1, bitcoin::Network::Testnet4)),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let result = handle_authorize(request, &mut session, ctx).await;
        assert!(result.is_ok());
        let messages = result.unwrap();
        let response = match &messages[..] {
            [Message::Response(r)] => r,
            _ => panic!("expected Response"),
        };
        let err = response.error.as_ref().unwrap();
        assert_eq!(err.code, 24, "should be UnauthorizedWorker (code 24)");
        assert_eq!(err.message, "Empty username");
    }
}

#[cfg(test)]
mod p2p_miner_address_tests {
    use super::*;
    use crate::accounting::stats::metrics;
    use crate::stratum::block_submit::FoundBlockSubmitter;
    use crate::stratum::difficulty_adjuster::DifficultyAdjuster;
    use crate::stratum::server::PoolMode;
    use crate::stratum::server::StratumContext;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::make_test_share_address;
    use crate::test_utils::setup_test_chain_store_handle;
    use bitcoindrpc::BitcoindRpcClient;
    use bitcoindrpc::test_utils::setup_mock_bitcoin_rpc;
    use p2poolv2_config::DEFAULT_VERSION_MASK;
    use tokio::sync::mpsc;

    /// BIP086 tweak of PUBKEY_G on testnet4.
    const SHARE_ADDRESS: &str =
        "tp2pool1pmfr3p9j00pfxjh0zmgp99y8zftmd3s5pmedqhyptwy6lm87hf5sss3v29v";
    const BITCOIN_ADDRESS: &str = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx";

    #[tokio::test]
    async fn authorize_stores_the_share_address_from_the_password() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            BITCOIN_ADDRESS.to_string(),
            Some(format!("p2p={SHARE_ADDRESS}")),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: None,
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        handle_authorize(request, &mut session, ctx).await.unwrap();

        assert_eq!(
            session.miner_address.map(|address| address.to_string()),
            Some(SHARE_ADDRESS.to_string())
        );
        // The two addresses are on different chains and must not be conflated.
        assert_eq!(session.btcaddress, Some(BITCOIN_ADDRESS.to_string()));
        assert!(session.parsed_address.is_some());
    }

    #[tokio::test]
    async fn authorize_without_a_p2p_option_uses_the_configured_share_address() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request =
            SimpleRequest::new_authorize(12345, BITCOIN_ADDRESS.to_string(), Some("x".to_string()));
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(SHARE_ADDRESS.parse().unwrap()),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        handle_authorize(request, &mut session, ctx).await.unwrap();

        assert_eq!(
            session.miner_address.map(|address| address.to_string()),
            Some(SHARE_ADDRESS.to_string())
        );
        assert_eq!(session.btcaddress, Some(BITCOIN_ADDRESS.to_string()));
        assert!(session.parsed_address.is_some());
    }

    #[tokio::test]
    async fn hydrapool_authorize_with_no_password_leaves_the_share_address_unset() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(12345, BITCOIN_ADDRESS.to_string(), None);
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::Hydrapool,
            miner_address: None,
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        handle_authorize(request, &mut session, ctx).await.unwrap();

        assert!(session.miner_address.is_none());
        assert_eq!(session.btcaddress, Some(BITCOIN_ADDRESS.to_string()));
        assert!(session.parsed_address.is_some());
    }

    /// A malformed p2p= address is a rejection, not a silent drop: the miner
    /// named an owner we cannot honour, and assigning their shares elsewhere
    /// would be worse than refusing the connection.
    #[tokio::test]
    async fn authorize_with_a_malformed_share_address_is_rejected() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            BITCOIN_ADDRESS.to_string(),
            Some("p2p=not-a-share-address".to_string()),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle.clone(),
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: None,
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let messages = handle_authorize(request, &mut session, ctx.clone())
            .await
            .unwrap();

        assert!(session.miner_address.is_none());
        assert!(session.username.is_none());
        assert!(session.btcaddress.is_none());
        assert!(session.parsed_address.is_none());
        assert!(session.workername.is_none());
        assert!(session.password.is_none());
        assert!(session.user_id.is_none());
        assert!(!session.needs_first_notify);
        assert!(
            session.auth_failed_once,
            "a rejected address must arm the two-strikes disconnect"
        );
        assert!(metrics_handle.get_metrics().await.users.is_empty());

        if let Message::Response(response) = &messages[0] {
            let message_text = format!("{:?}", response.error);
            assert!(
                response.error.is_some(),
                "a malformed share address must be reported to the miner"
            );
            assert!(
                message_text.contains("p2p="),
                "the error must name the option the miner has to fix: {message_text}"
            );
        } else {
            panic!("Expected a Response message");
        }

        let retry_request = SimpleRequest::new_authorize(
            12346,
            BITCOIN_ADDRESS.to_string(),
            Some(format!("p2p={SHARE_ADDRESS}")),
        );
        let retry_messages = handle_authorize(retry_request, &mut session, ctx)
            .await
            .unwrap();

        assert!(matches!(
            retry_messages.as_slice(),
            [Message::Response(response), Message::SetDifficulty(_)] if response.error.is_none()
        ));
        assert!(session.user_id.is_some());
        assert_eq!(
            session.miner_address.map(|address| address.to_string()),
            Some(SHARE_ADDRESS.to_string())
        );
    }

    /// A miner supplying both options must get both. This is the regression
    /// guard for parsing the password once and using two of its fields.
    #[tokio::test]
    async fn share_address_and_difficulty_are_both_applied_from_one_password() {
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            BITCOIN_ADDRESS.to_string(),
            Some(format!("p2p={SHARE_ADDRESS},d=500")),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: None,
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        handle_authorize(request, &mut session, ctx).await.unwrap();

        assert_eq!(
            session.miner_address.map(|address| address.to_string()),
            Some(SHARE_ADDRESS.to_string())
        );
        assert_eq!(session.btcaddress, Some(BITCOIN_ADDRESS.to_string()));
        assert!(session.parsed_address.is_some());
        assert_eq!(session.difficulty_adjuster.get_current_difficulty(), 500);
    }

    /// The conflict rule end to end: a miner naming a different owner than the
    /// node's configured one must be told, through `handle_authorize` rather
    /// than only in the resolver. Nothing else proves the rejection survives
    /// the wiring and reaches the client.
    #[tokio::test]
    async fn authorize_with_a_conflicting_share_address_is_rejected() {
        let configured = make_test_share_address(2, bitcoin::Network::Testnet4);
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let request = SimpleRequest::new_authorize(
            12345,
            BITCOIN_ADDRESS.to_string(),
            Some(format!("p2p={SHARE_ADDRESS}")),
        );
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle.clone(),
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(configured),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let messages = handle_authorize(request, &mut session, ctx).await.unwrap();

        // The miner is not adopted in any form: no session state, no stored
        // user, no metrics entry for an address the node refused.
        assert!(session.miner_address.is_none());
        assert!(session.username.is_none());
        assert!(session.btcaddress.is_none());
        assert!(session.user_id.is_none());
        assert!(metrics_handle.get_metrics().await.users.is_empty());
        assert!(
            session.auth_failed_once,
            "a rejected address must arm the two-strikes disconnect"
        );

        // Naming both addresses matters: the fix could belong to the miner or
        // the operator, and neither can act on "mismatch" alone.
        let Message::Response(response) = &messages[0] else {
            panic!("Expected a Response message");
        };
        let message_text = format!("{:?}", response.error);
        assert!(response.error.is_some(), "{message_text}");
        assert!(message_text.contains(SHARE_ADDRESS), "{message_text}");
        assert!(
            message_text.contains(&configured.to_string()),
            "{message_text}"
        );
    }

    /// The second half of "disconnect the client with a clear error": the first
    /// attempt is answered, a repeat is dropped. Reachable only because
    /// rejection leaves `session.username` unset, so a retry gets past the
    /// already-authorized guard and reaches the two-strikes branch.
    #[tokio::test]
    async fn a_repeated_conflicting_share_address_disconnects() {
        let configured = make_test_share_address(2, bitcoin::Network::Testnet4);
        let mut session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Testnet4,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: Some(configured),
            share_chain: crate::config::Chain::Bitcoin,
            bch_share_network: None,
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let first = handle_authorize(
            SimpleRequest::new_authorize(
                1,
                BITCOIN_ADDRESS.to_string(),
                Some(format!("p2p={SHARE_ADDRESS}")),
            ),
            &mut session,
            ctx.clone(),
        )
        .await
        .expect("the first attempt must be answered, not cut");

        // The first attempt has to be a *rejection*. Without this the second
        // Err below would also be produced by a first attempt that succeeded
        // and left the session authorized, which is a different code path.
        let Message::Response(response) = &first[0] else {
            panic!("Expected a Response message");
        };
        assert!(
            response.error.is_some(),
            "the first conflicting attempt must be rejected"
        );

        let second = handle_authorize(
            SimpleRequest::new_authorize(
                2,
                BITCOIN_ADDRESS.to_string(),
                Some(format!("p2p={SHARE_ADDRESS}")),
            ),
            &mut session,
            ctx,
        )
        .await;

        let Err(Error::AuthorizationFailure(reason)) = second else {
            panic!("a repeat offence must disconnect, got {second:?}");
        };
        // Naming the offending address is what distinguishes this from the
        // already-authorized guard, which carries no address at all.
        assert!(
            reason.contains(SHARE_ADDRESS),
            "must disconnect for the share address, not the already-authorized \
             guard, got {reason:?}"
        );
    }

    #[tokio::test]
    async fn bch_authorize_accepts_p2p_self_for_p2pkh_and_rejects_p2sh() {
        use crate::address::bch_share::{BchShareNetwork, CashAddrType, encode_cashaddr};

        let key_hash = [0x42; 20];
        let p2pkh = encode_cashaddr("bchreg", CashAddrType::PayToPublicKeyHash, &key_hash);
        let p2sh = encode_cashaddr("bchreg", CashAddrType::PayToScriptHash, &[0x55; 20]);
        let (_mock_rpc_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let stats_dir = tempfile::tempdir().unwrap();
        let metrics_handle = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
            .await
            .unwrap();
        let (chain_store_handle, _temp_dir) = setup_test_chain_store_handle(true).await;
        let tracker_handle = start_tracker_actor();
        let (emissions_tx, _emissions_rx) = mpsc::channel(10);
        let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);

        let ctx = StratumContext {
            found_block_submitter: FoundBlockSubmitter::single_attempt(),
            tracker_handle,
            bitcoindrpc_client: BitcoindRpcClient::new(
                &bitcoinrpc_config.url,
                &bitcoinrpc_config.username,
                &bitcoinrpc_config.password,
            )
            .unwrap(),
            start_difficulty: 1000,
            minimum_difficulty: 1,
            maximum_difficulty: None,
            ignore_difficulty: false,
            validate_addresses: true,
            emissions_tx,
            pplns_shares_tx,
            network: bitcoin::network::Network::Regtest,
            metrics: metrics_handle,
            chain_store_handle,
            mode: PoolMode::P2poolv2,
            miner_address: None,
            share_chain: crate::config::Chain::BitcoinCash,
            bch_share_network: Some(BchShareNetwork::Regtest),
            cash_share: None,
            template_refresh_tx: None,
            merge_mining_logs: None,
            weak_share_tx: None,
        };

        let mut ok_session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let messages = handle_authorize(
            SimpleRequest::new_authorize(1, p2pkh, Some("p2p=SELF".to_string())),
            &mut ok_session,
            ctx.clone(),
        )
        .await
        .unwrap();
        let Message::Response(response) = &messages[0] else {
            panic!("Expected a Response message");
        };
        assert!(response.error.is_none(), "{:?}", response.error);
        assert_eq!(
            ok_session.share_owner,
            Some(ShareOwner::CashP2pkh(key_hash))
        );

        let mut bad_session = Session::<DifficultyAdjuster>::new(1, 1, None, DEFAULT_VERSION_MASK);
        let messages = handle_authorize(
            SimpleRequest::new_authorize(2, p2sh, Some("p2p=self".to_string())),
            &mut bad_session,
            ctx,
        )
        .await
        .unwrap();
        let Message::Response(response) = &messages[0] else {
            panic!("Expected a Response message");
        };
        assert!(response.error.is_some());
        assert!(bad_session.share_owner.is_none());
    }
}

#[cfg(test)]
mod donation_tests;
