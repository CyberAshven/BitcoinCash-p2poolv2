// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::signal::ShutdownReason;
use bitcoindrpc::{BitcoinRpcConfig, BitcoindRpcClient, BitcoindRpcError};
use p2poolv2_lib::config::BitcoinCashNetwork;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};

/// `RPC_INVALID_PARAMETER`, BCHN's answer to `getblockhash` for a height
/// past its chain's tip.
const RPC_INVALID_PARAMETER: i32 = -8;

/// Wait before a node that says it is syncing is asked again. Doubles after
/// each such answer up to `maximum`.
#[derive(Debug, Clone, Copy)]
pub struct SyncPoll {
    pub initial: Duration,
    pub maximum: Duration,
}

/// A synced node can say "syncing" for a moment (seen from Knuth on chipnet),
/// and the pool stands still until it is asked again, so the first questions
/// follow quickly. A first sync takes hours and is asked about once a minute.
pub const SYNC_POLL: SyncPoll = SyncPoll {
    initial: Duration::from_secs(1),
    maximum: Duration::from_secs(60),
};

impl SyncPoll {
    /// The wait that follows `wait` when the node still says it is syncing.
    fn after(self, wait: Duration) -> Duration {
        (wait * 2).min(self.maximum)
    }
}

#[derive(Debug)]
pub enum PreflightError {
    NotSynced,
    Rpc(BitcoindRpcError),
    ShutdownRequested(ShutdownReason),
    /// The node in `[bitcoinrpc]` is not BCHN on the configured Bitcoin Cash
    /// network. The text says what was found and what to do.
    NotBitcoinCash(String),
}

impl std::fmt::Display for PreflightError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreflightError::NotSynced => write!(f, "Bitcoin node still in initial block download"),
            PreflightError::Rpc(e) => write!(f, "{e}"),
            PreflightError::ShutdownRequested(_) => {
                write!(f, "shutdown requested before the Bitcoin node was ready")
            }
            PreflightError::NotBitcoinCash(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for PreflightError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PreflightError::Rpc(e) => Some(e),
            PreflightError::NotSynced => None,
            PreflightError::ShutdownRequested(_) => None,
            PreflightError::NotBitcoinCash(_) => None,
        }
    }
}

async fn check_synced(bitcoind: &BitcoindRpcClient) -> Result<(), PreflightError> {
    let is_in_ibd = bitcoind
        .in_initial_block_download()
        .await
        .map_err(PreflightError::Rpc)?;

    if is_in_ibd {
        return Err(PreflightError::NotSynced);
    }

    Ok(())
}

/// The network name as `bitcoin_cash_network` spells it in the config.
fn config_name(network: BitcoinCashNetwork) -> &'static str {
    match network {
        BitcoinCashNetwork::Mainnet => "mainnet",
        BitcoinCashNetwork::Chipnet => "chipnet",
        BitcoinCashNetwork::Regtest => "regtest",
        BitcoinCashNetwork::Scalenet => "scalenet",
    }
}

fn rpc_client(bitcoinrpc_config: &BitcoinRpcConfig) -> Result<BitcoindRpcClient, PreflightError> {
    BitcoindRpcClient::new(
        &bitcoinrpc_config.url,
        &bitcoinrpc_config.username,
        &bitcoinrpc_config.password,
    )
    .map_err(PreflightError::Rpc)
}

/// Refuse a node whose `getblockchaininfo` chain is none of the names
/// Bitcoin Cash nodes give `network` ([`BitcoinCashNetwork::node_chain_names`]:
/// `main` or `mainnet`, `chip` or `chipnet`, `regtest`), in any case.
///
/// Run before waiting for the node to sync, so a node on the wrong network
/// is refused at once instead of after its initial block download. A
/// Bitcoin, Bitcoin SV or eCash node can report the same name (`main`,
/// `mainnet`, `regtest`), so [`check_bitcoin_cash_block`] runs after the
/// sync.
async fn check_bitcoin_cash_chain_name(
    bitcoind: &BitcoindRpcClient,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let info = bitcoind
        .getblockchaininfo()
        .await
        .map_err(PreflightError::Rpc)?;
    let names = network.node_chain_names();
    let name = config_name(network);
    match info.chain.as_deref() {
        Some(chain) if names.iter().any(|known| chain.eq_ignore_ascii_case(known)) => Ok(()),
        Some(chain) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] is on chain \"{chain}\", but bitcoin_cash_network = \
             \"{name}\" needs a node on chain \"{}\". Point [bitcoinrpc] at a node on Bitcoin \
             Cash {name}, or set bitcoin_cash_network to the node's network.",
            names.join("\" or \"")
        ))),
        None => Err(PreflightError::NotBitcoinCash(
            "The node in [bitcoinrpc] reports no chain in getblockchaininfo. P2Pool on \
             Bitcoin Cash needs a node that names its network there."
                .to_string(),
        )),
    }
}

/// Refuse a node that lacks Bitcoin Cash's own block on `network`
/// ([`BitcoinCashNetwork::bch_only_block`]): a Bitcoin, Bitcoin SV or eCash
/// node, or a BCHN node on another test network. Run once the node has
/// synced, so it has the block. Regtest has no such block and is not checked.
async fn check_bitcoin_cash_block(
    bitcoind: &BitcoindRpcClient,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    let Some((height, expected)) = network.bch_only_block() else {
        info!("Regtest has no Bitcoin Cash only block to check the node against");
        return Ok(());
    };
    let name = config_name(network);
    match bitcoind.get_block_hash(height).await {
        Ok(hash) if hash == expected => {
            info!("The node is on Bitcoin Cash {name}: its block {height} is {expected}");
            Ok(())
        }
        Ok(hash) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] has block {hash} at height {height}, but Bitcoin Cash \
             {name} has {expected}. The node follows another chain, such as Bitcoin, Bitcoin \
             SV or eCash. P2Pool will not mine for it: point [bitcoinrpc] at a BCHN node on \
             Bitcoin Cash {name}."
        ))),
        Err(BitcoindRpcError::RpcError {
            code: RPC_INVALID_PARAMETER,
            message,
        }) => Err(PreflightError::NotBitcoinCash(format!(
            "The node in [bitcoinrpc] has no block at height {height} ({message}), where \
             Bitcoin Cash {name} has {expected}, although it reports that it has synced. It is \
             not on Bitcoin Cash {name}: point [bitcoinrpc] at a BCHN node on that network."
        ))),
        Err(error) => Err(PreflightError::Rpc(error)),
    }
}

/// Check, before waiting for the node to sync, that the node in
/// `[bitcoinrpc]` reports BCHN's chain name for `network`.
async fn verify_bitcoin_cash_chain_name(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    check_bitcoin_cash_chain_name(&rpc_client(bitcoinrpc_config)?, network).await
}

/// Check, once the node has synced, that the node in `[bitcoinrpc]` has
/// Bitcoin Cash's own block for `network`.
async fn verify_bitcoin_cash_block(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: BitcoinCashNetwork,
) -> Result<(), PreflightError> {
    check_bitcoin_cash_block(&rpc_client(bitcoinrpc_config)?, network).await
}

/// Wait until the node in `[bitcoinrpc]` is ready for the pool to mine on.
///
/// A shutdown signalled via `shutdown_rx` ends this at once with
/// `PreflightError::ShutdownRequested`: also one from before this call, as
/// while the store opened, and one that comes while a question is open, which
/// a node that hangs can leave unanswered for half a minute.
pub async fn verify_bitcoin_node(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: Option<BitcoinCashNetwork>,
    poll: SyncPoll,
    mut shutdown_rx: watch::Receiver<ShutdownReason>,
) -> Result<(), PreflightError> {
    tokio::select! {
        checked = check_bitcoin_node(bitcoinrpc_config, network, poll) => checked,
        stopped = shutdown_rx.wait_for(|reason| *reason != ShutdownReason::None) => {
            let reason = stopped.map_or(ShutdownReason::Error, |reason| *reason);
            Err(PreflightError::ShutdownRequested(reason))
        }
    }
}

/// Wait until the node has synced. For a Bitcoin Cash `network` its chain name
/// is checked before, so that a node on another network is refused at once,
/// and Bitcoin Cash's own block after, when the node has it.
async fn check_bitcoin_node(
    bitcoinrpc_config: &BitcoinRpcConfig,
    network: Option<BitcoinCashNetwork>,
    poll: SyncPoll,
) -> Result<(), PreflightError> {
    if let Some(network) = network {
        verify_bitcoin_cash_chain_name(bitcoinrpc_config, network).await?;
    }
    wait_for_bitcoin_node_synced(bitcoinrpc_config, poll).await?;
    if let Some(network) = network {
        verify_bitcoin_cash_block(bitcoinrpc_config, network).await?;
    }
    Ok(())
}

/// Waits for the Bitcoin node to finish initial block download, asking
/// again after the waits of `poll` and logging progress, instead of failing
/// immediately.
///
/// Once the node has said that it is syncing, its address and login are known
/// to be right, so an error that may pass
/// ([`BitcoindRpcError::is_transient`]), as while the node restarts, is waited
/// out in the same way. Any other error is returned right away, and so is
/// every error of the first question.
async fn wait_for_bitcoin_node_synced(
    bitcoinrpc_config: &BitcoinRpcConfig,
    poll: SyncPoll,
) -> Result<(), PreflightError> {
    let bitcoind = rpc_client(bitcoinrpc_config)?;
    let mut wait = poll.initial;
    let mut has_answered = false;
    loop {
        match check_synced(&bitcoind).await {
            Ok(()) => return Ok(()),
            Err(PreflightError::NotSynced) => {
                has_answered = true;
                warn!(
                    "Bitcoin node still syncing, checking again in {}s...",
                    wait.as_secs()
                );
            }
            Err(PreflightError::Rpc(error)) if has_answered && error.is_transient() => {
                warn!(
                    "Bitcoin node is away or starting ({error}), checking again in {}s...",
                    wait.as_secs()
                );
            }
            Err(e) => return Err(e),
        }
        tokio::time::sleep(wait).await;
        wait = poll.after(wait);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::time::Instant;
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{body_partial_json, header, method, path},
    };

    async fn setup_mock_bitcoin_rpc() -> (MockServer, BitcoinRpcConfig) {
        let mock_server = MockServer::start().await;
        let config = BitcoinRpcConfig {
            url: mock_server.uri(),
            username: "testuser".to_string(),
            password: "testpass".to_string(),
        };
        (mock_server, config)
    }

    fn test_auth_header() -> String {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{}:{}", "testuser", "testpass"))
        )
    }

    #[tokio::test]
    async fn check_synced_returns_ok_when_not_in_ibd() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": false,
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let bitcoind = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap();
        let result = check_synced(&bitcoind).await;
        assert!(result.is_ok(), "check_synced returned an error");
    }

    #[tokio::test]
    async fn check_synced_returns_err_when_in_ibd() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": true,
                },
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let bitcoind = BitcoindRpcClient::new(
            &bitcoinrpc_config.url,
            &bitcoinrpc_config.username,
            &bitcoinrpc_config.password,
        )
        .unwrap();
        let result = check_synced(&bitcoind).await;
        assert!(
            result.is_err(),
            "check_synced should return error when in IBD"
        );
    }

    #[tokio::test]
    async fn wait_for_bitcoin_node_synced_retries_until_synced() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;

        // First two checks: still syncing
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": true,
                },
                "error": null,
                "id": 0
            })))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&mock_server)
            .await;

        // After that: synced
        Mock::given(method("POST"))
            .and(path("/"))
            .and(header("Authorization", test_auth_header().as_str()))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockchaininfo",
                "params": [],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {
                    "initialblockdownload": false,
                },
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let fast_poll = SyncPoll {
            initial: Duration::from_millis(10),
            maximum: Duration::from_millis(20),
        };
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, fast_poll).await;
        assert!(
            result.is_ok(),
            "wait_for_bitcoin_node_synced should eventually succeed once the node is synced"
        );
    }

    /// Knuth, synced, says "syncing" for a moment at times. A pool that
    /// starts in that moment asks again after a second, not after minutes.
    #[tokio::test]
    async fn a_node_that_says_syncing_once_is_asked_again_within_seconds() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            wait_for_bitcoin_node_synced(&bitcoinrpc_config, SYNC_POLL),
        )
        .await;

        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
    }

    #[tokio::test]
    async fn a_node_that_restarts_while_it_syncs_is_asked_again() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        //* BCHN's answer while it starts.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -28, "message": "Loading block index..."},
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(2)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(3)
            .expect(1)
            .mount(&mock_server)
            .await;

        let fast_poll = SyncPoll {
            initial: Duration::from_millis(10),
            maximum: Duration::from_millis(20),
        };
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, fast_poll).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// The node takes the question and does not answer. The stop comes then,
    /// long before the client gives the question up.
    #[tokio::test]
    async fn a_stop_ends_the_wait_while_a_question_is_open() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                shutdown_tx.send(ShutdownReason::Signal).unwrap();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(&bitcoinrpc_config, None, SYNC_POLL, shutdown_rx),
        )
        .await;

        assert!(
            matches!(
                result,
                Ok(Err(PreflightError::ShutdownRequested(
                    ShutdownReason::Signal
                )))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_question_for_the_chain_name() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        Mock::given(method("POST"))
            .respond_with(move |_: &Request| {
                shutdown_tx.send(ShutdownReason::Signal).unwrap();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(
                &bitcoinrpc_config,
                Some(BitcoinCashNetwork::Chipnet),
                SYNC_POLL,
                shutdown_rx,
            ),
        )
        .await;

        assert!(
            matches!(
                result,
                Ok(Err(PreflightError::ShutdownRequested(
                    ShutdownReason::Signal
                )))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_stop_ends_the_question_for_the_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        let (shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chip", "initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockhash"}),
            ))
            .respond_with(move |_: &Request| {
                shutdown_tx.send(ShutdownReason::Signal).unwrap();
                ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
            })
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(
                &bitcoinrpc_config,
                Some(BitcoinCashNetwork::Chipnet),
                SYNC_POLL,
                shutdown_rx,
            ),
        )
        .await;

        assert!(
            matches!(
                result,
                Ok(Err(PreflightError::ShutdownRequested(
                    ShutdownReason::Signal
                )))
            ),
            "{result:?}"
        );
    }

    /// The stop came while the store opened, before these checks listened for
    /// one, and the node goes on syncing.
    #[tokio::test]
    async fn a_stop_from_before_the_checks_ends_them() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        let (shutdown_tx, _signal_handler) = watch::channel(ShutdownReason::None);
        shutdown_tx.send(ShutdownReason::Signal).unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(&bitcoinrpc_config, None, SYNC_POLL, shutdown_tx.subscribe()),
        )
        .await;

        assert!(
            matches!(
                result,
                Ok(Err(PreflightError::ShutdownRequested(
                    ShutdownReason::Signal
                )))
            ),
            "{result:?}"
        );
    }

    /// As when the store writer ends in that time: the node then ends with
    /// the exit code of a failure.
    #[tokio::test]
    async fn a_stop_because_of_an_error_says_so() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::Error);

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(&bitcoinrpc_config, None, SYNC_POLL, shutdown_rx),
        )
        .await;

        assert!(
            matches!(
                result,
                Ok(Err(PreflightError::ShutdownRequested(
                    ShutdownReason::Error
                )))
            ),
            "{result:?}"
        );
    }

    /// Refused at once: its first download could take days.
    #[tokio::test]
    async fn a_syncing_node_on_another_network_is_not_waited_for() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "main", "initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);

        let result = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bitcoin_node(
                &bitcoinrpc_config,
                Some(BitcoinCashNetwork::Chipnet),
                SYNC_POLL,
                shutdown_rx,
            ),
        )
        .await;

        assert!(
            matches!(result, Ok(Err(PreflightError::NotBitcoinCash(_)))),
            "{result:?}"
        );
    }

    /// A node that still syncs may not have the block yet, so it is asked for
    /// it only after that.
    #[tokio::test]
    async fn a_node_is_asked_for_the_block_once_it_has_synced() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        //* The chain name, then the first question whether it has synced.
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chip", "initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(2)
            .with_priority(1)
            .expect(2)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chip", "initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash",
                "params": [115252],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "00000000040ba9641ba98a37b2e5ceead38e4e2930ac8f145c8094f94c708727",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(ShutdownReason::None);
        let fast_poll = SyncPoll {
            initial: Duration::from_millis(10),
            maximum: Duration::from_millis(20),
        };

        let result = verify_bitcoin_node(
            &bitcoinrpc_config,
            Some(BitcoinCashNetwork::Chipnet),
            fast_poll,
            shutdown_rx,
        )
        .await;

        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    async fn an_error_of_the_first_question_ends_the_wait() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -28, "message": "Loading block index..."},
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, SYNC_POLL).await;

        assert!(
            matches!(
                result,
                Err(PreflightError::Rpc(BitcoindRpcError::RpcError {
                    code: -28,
                    ..
                }))
            ),
            "{result:?}"
        );
    }

    /// Asking again does not change a refused login: the node came back with
    /// another password.
    #[tokio::test]
    async fn a_refused_login_ends_the_wait_for_a_syncing_node() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(2)
            .expect(1)
            .mount(&mock_server)
            .await;

        let fast_poll = SyncPoll {
            initial: Duration::from_millis(10),
            maximum: Duration::from_millis(20),
        };
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, fast_poll).await;

        assert!(
            matches!(
                result,
                Err(PreflightError::Rpc(BitcoindRpcError::HttpError {
                    status_code: 401,
                    ..
                }))
            ),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn the_wait_for_a_syncing_node_grows_with_each_answer() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .up_to_n_times(3)
            .with_priority(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .with_priority(2)
            .mount(&mock_server)
            .await;

        let poll = SyncPoll {
            initial: Duration::from_millis(100),
            maximum: Duration::from_millis(400),
        };
        let started = Instant::now();
        let result = wait_for_bitcoin_node_synced(&bitcoinrpc_config, poll).await;

        assert!(result.is_ok(), "{result:?}");
        //* 100, 200 and 400 ms. Three waits of 100 ms would end after 300.
        assert!(started.elapsed() >= Duration::from_millis(700));
    }

    #[test]
    fn the_wait_for_a_syncing_node_doubles_up_to_a_minute() {
        let below = SYNC_POLL.after(Duration::from_secs(29));
        let at = SYNC_POLL.after(Duration::from_secs(30));
        let above = SYNC_POLL.after(Duration::from_secs(31));

        assert_eq!(below, Duration::from_secs(58));
        assert_eq!(at, Duration::from_secs(60));
        assert_eq!(above, Duration::from_secs(60));
    }

    /// A made-up hash that is not Bitcoin Cash's block 661,648. It stands
    /// for what a Bitcoin, Bitcoin SV or eCash node answers at that height.
    const OTHER_CHAIN_BLOCK_HASH: &str =
        "0000000000000000000a9f7f4a8b4b5a0d32d5e6a4c6a1d1c1b2a2e2f3a4b5c6";

    #[tokio::test]
    async fn a_bchn_chipnet_node_passes_the_chain_name_check() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chip", "initialblockdownload": true},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// BCHD 0.22.4 names its networks `mainnet` and `chipnet` and reports no
    /// `initialblockdownload`.
    #[tokio::test]
    async fn a_bchd_node_passes_the_chain_name_check() {
        for (chain, network) in [
            ("mainnet", BitcoinCashNetwork::Mainnet),
            ("chipnet", BitcoinCashNetwork::Chipnet),
        ] {
            let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
            Mock::given(method("POST"))
                .and(body_partial_json(
                    serde_json::json!({"method": "getblockchaininfo"}),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "result": {"chain": chain, "blocks": 0, "headers": 0, "pruned": false},
                    "error": null,
                    "id": 0
                })))
                .mount(&mock_server)
                .await;

            let result = verify_bitcoin_cash_chain_name(&bitcoinrpc_config, network).await;

            assert!(result.is_ok(), "{chain}: {result:?}");
        }
    }

    /// Mounts a `getblockchaininfo` answer without `initialblockdownload`,
    /// as BCHD gives, and `template` as the answer to a Bitcoin Cash
    /// template request. The server answers while it is kept.
    async fn node_without_download_flag(
        template: serde_json::Value,
    ) -> (MockServer, BitcoindRpcClient) {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "chipnet", "blocks": 280000},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblocktemplate",
                "params": [{"capabilities": ["coinbasevalue", "coinbase/append", "workid"]}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(template))
            .mount(&mock_server)
            .await;
        let bitcoind = rpc_client(&bitcoinrpc_config).unwrap();
        (mock_server, bitcoind)
    }

    #[tokio::test]
    async fn a_node_without_the_download_flag_that_gives_a_template_is_synced() {
        let (_server, bitcoind) = node_without_download_flag(serde_json::json!({
            "result": {"height": 280001, "coinbasevalue": 312500000, "transactions": []},
            "error": null,
            "id": 0
        }))
        .await;

        let result = check_synced(&bitcoind).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// BCHD's answer to a template request while it downloads the chain.
    #[tokio::test]
    async fn a_node_without_the_download_flag_still_downloading_is_not_synced() {
        let (_server, bitcoind) = node_without_download_flag(serde_json::json!({
            "result": null,
            "error": {"code": -10, "message": "Bitcoin is downloading blocks..."},
            "id": 0
        }))
        .await;

        let result = check_synced(&bitcoind).await;

        assert!(
            matches!(result, Err(PreflightError::NotSynced)),
            "{result:?}"
        );
    }

    /// BCHN on testnet4 uses chipnet's genesis and CashAddr prefix, so only
    /// the chain name tells them apart before sync.
    #[tokio::test]
    async fn a_testnet4_node_is_refused_for_chipnet() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"chain": "test4", "initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a testnet4 node was not refused: {result:?}");
        };
        assert!(reason.contains("\"test4\""), "{reason}");
        assert!(reason.contains("\"chip\""), "{reason}");
    }

    #[tokio::test]
    async fn a_node_reporting_no_chain_is_refused() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockchaininfo"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"initialblockdownload": false},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_chain_name(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        assert!(matches!(result, Err(PreflightError::NotBitcoinCash(_))));
    }

    #[tokio::test]
    async fn a_bchn_mainnet_node_has_the_bitcoin_cash_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash",
                "params": [661648],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "0000000000000000029e471c41818d24b8b74c911071c4ef0b4a0509f9b5a8ce",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// A Bitcoin, Bitcoin SV or eCash node also says chain "main"; its block
    /// at 661,648 gives it away.
    #[tokio::test]
    async fn a_node_on_another_chain_is_refused_by_its_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockhash"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": OTHER_CHAIN_BLOCK_HASH,
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Mainnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a node on another chain was not refused: {result:?}");
        };
        assert!(reason.contains(OTHER_CHAIN_BLOCK_HASH), "{reason}");
        assert!(reason.contains("eCash"), "{reason}");
    }

    #[tokio::test]
    async fn a_node_without_the_block_height_is_refused() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "getblockhash"}),
            ))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "result": null,
                "error": {"code": -8, "message": "Block height out of range"},
                "id": 0
            })))
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Chipnet).await;

        let Err(PreflightError::NotBitcoinCash(reason)) = result else {
            panic!("a node without block 115252 was not refused: {result:?}");
        };
        assert!(reason.contains("115252"), "{reason}");
    }

    #[tokio::test]
    async fn a_bchn_scalenet_node_has_its_reorg_floor_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .and(body_partial_json(serde_json::json!({
                "method": "getblockhash",
                "params": [10000],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": "00000000b711dc753130e5083888d106f99b920b1b8a492eb5ac41d40e482905",
                "error": null,
                "id": 0
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Scalenet).await;

        assert!(result.is_ok(), "{result:?}");
    }

    /// Regtest blocks are local, so there is no Bitcoin Cash only block to
    /// ask for.
    #[tokio::test]
    async fn regtest_is_not_asked_for_a_block() {
        let (mock_server, bitcoinrpc_config) = setup_mock_bitcoin_rpc().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&mock_server)
            .await;

        let result =
            verify_bitcoin_cash_block(&bitcoinrpc_config, BitcoinCashNetwork::Regtest).await;

        assert!(result.is_ok(), "{result:?}");
    }
}
