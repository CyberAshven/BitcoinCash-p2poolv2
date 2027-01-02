use super::*;
use crate::accounting::stats::metrics;
use crate::config::{Chain, DEFAULT_VERSION_MASK, PoolMode};
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::share_block::ShareHeader;
use crate::shares::share_commitment::ShareCommitment;
use crate::stratum::block_submit::FoundBlockSubmitter;
use crate::stratum::merge_disclosure::extensions_required_error_payload;
use crate::stratum::sv2::LongerJobsBudget;
use crate::stratum::sv2::PoolTransactionCache;
use crate::stratum::sv2::large_templates::LARGE_TEMPLATES_EXTENSION;
use crate::stratum::sv2::payout_outputs::{
    EXACT_OUTPUTS, INVALID_REQUEST, PAYOUT_OUTPUTS_STALE, REQUEST_PAYOUT_OUTPUTS,
    REQUEST_PAYOUT_OUTPUTS_ERROR, REQUEST_PAYOUT_OUTPUTS_SUCCESS, RequestPayoutOutputsError,
    RequestPayoutOutputsSuccess, STALE_PAYOUT_OUTPUTS, VERIFY_PAYOUT_OUTPUTS,
    VERIFY_PAYOUT_OUTPUTS_ERROR,
};
use crate::stratum::sv2::session::encode_message;
use crate::stratum::work::merge_tokens::{MergeMinedToken, TokenSet};
use crate::stratum::work::prepared_notify::token_split;
use crate::stratum::work::tracker::start_tracker_actor;
use crate::test_utils::test_bch_prepared_with_payee_count;
use crate::test_utils::{
    TestLog, TestSv2Client, bch_template_transaction, test_bch_custom_job,
    test_bch_custom_job_with_leaves, test_bch_prepared, test_bch_prepared_on_anchor,
    test_bch_prepared_with_cuts, test_bch_solve_custom_job, test_bch_stratum_context,
    test_custom_job_from_payout_outputs, test_declared_coinbase_parts, test_declared_script_head,
    test_declared_script_prefix, test_payout_outputs_request, test_sv2_authority, test_sv2_setup,
    test_verify_payout_outputs_request,
};
use crate::test_utils::{make_test_share_address, setup_test_chain_store_handle};
#[cfg(target_os = "linux")]
use crate::utils::tcp_listener::ACCEPT_ERROR_DELAY;
use binary_sv2::U256;
use binary_sv2::{B016M, B032, B064K, B0255, Seq064K};
use bitcoin::consensus::{deserialize, serialize};
use bitcoin::hashes::Hash;
use bitcoin::secp256k1::{Keypair, Secp256k1};
use bitcoin::{BlockHash, Network};
use bitcoindrpc::BitcoindRpcClient;
use codec_sv2::{Handshake, NoiseEncoder};
use common_messages_sv2::{
    MESSAGE_TYPE_SETUP_CONNECTION, MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS, Protocol, SetupConnection,
};
use framing_sv2::framing::SerializedFrame;
use job_declaration_sv2::{
    AllocateMiningJobToken, AllocateMiningJobTokenSuccess, DeclareMiningJob,
    DeclareMiningJobSuccess, MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
    MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS, MESSAGE_TYPE_DECLARE_MINING_JOB,
    MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS, MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS,
    MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS, MESSAGE_TYPE_PUSH_SOLUTION,
    ProvideMissingTransactions, ProvideMissingTransactionsSuccess, PushSolution,
};
use mining_sv2::{
    CloseChannel, MESSAGE_TYPE_CLOSE_CHANNEL, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
    MESSAGE_TYPE_NEW_MINING_JOB, MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR,
    MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL, MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS,
    NewExtendedMiningJob, NewMiningJob, OpenMiningChannelError, OpenStandardMiningChannel,
};
use mining_sv2::{
    MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL, MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS,
    OpenExtendedMiningChannel,
};
use mining_sv2::{
    MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR, MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS,
    MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED, MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS,
    OpenExtendedMiningChannelSuccess, SetCustomMiningJobError, SetCustomMiningJobSuccess,
    SubmitSharesExtended, SubmitSharesSuccess,
};
use noise_sv2::{INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE, Initiator};
use p2poolv2_wallet::bch_share::{BchShareNetwork, encode_payout_address};
use tokio::sync::mpsc;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method},
};

#[tokio::test]
async fn withdrawing_work_closes_the_sv2_connection() {
    let (context, _emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut listener = bind("127.0.0.1", 0).await.unwrap();
    let _client = TcpStream::connect(listener.first_local_addr().unwrap())
        .await
        .unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let permits = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&permits).acquire_owned().await.unwrap();
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let (templates, receiver) = watch::channel(Some(test_bch_prepared()));
    let (_shutdown_sender, shutdown) = watch::channel(());
    let connection = tokio::spawn(handle_connection(
        stream,
        peer,
        permit,
        registry,
        Some(Sv2Mining {
            ctx: context,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx: receiver,
        }),
        None,
        None,
        shutdown,
    ));
    templates.send(None).unwrap();
    timeout(Duration::from_secs(5), connection)
        .await
        .expect("withdrawal must close a connection holding previous work")
        .unwrap();
    assert_eq!(permits.available_permits(), 1);
}

/// A node with no file descriptor left cannot take the miner that waits at its
/// port, so every accept fails at once. The listener keeps trying, and the
/// pause between two attempts keeps it from filling the disk with one error.
#[tokio::test]
#[cfg(target_os = "linux")]
async fn a_failing_accept_is_retried_after_a_pause() {
    let (log, _capture) = TestLog::capture();
    let (_shutdown_sender, shutdown) = watch::channel(());
    let started = Instant::now();
    tokio::spawn(serve(
        TcpListenerSet::refusing_accepts(),
        Arc::new(Semaphore::new(1)),
        PoolTransactionCache::new(),
        None,
        None,
        None,
        None,
        false,
        shutdown,
    ));

    let failures = timeout(Duration::from_secs(5), async {
        loop {
            let failures = log.text().matches("Stratum V2 accept failed").count();
            if failures >= 2 {
                return failures;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a failed accept must be tried again");

    let pauses = started.elapsed().as_millis() / ACCEPT_ERROR_DELAY.as_millis();
    assert!(
        failures as u128 <= pauses + 1,
        "{failures} attempts within {pauses} pauses"
    );
}

#[tokio::test]
async fn encrypted_bch_job_declaration_modes_install_mine_and_emit() {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "getblocktemplate"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 0})),
        )
        .expect(1)
        .mount(&rpc)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 1})),
        )
        // The miner's share and the declarator's PushSolution each submit
        // the Full-Template block.
        .expect(if cfg!(feature = "sim") { 0 } else { 2 })
        .mount(&rpc)
        .await;
    // A node taking a 1% donation and a 1% fee, so a declarator's token
    // leaves carry both in their split.
    let fee_address = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0xfe; 20]),
        Network::Regtest,
    );
    let prepared = test_bch_prepared_with_cuts(Some(100), Some(fee_address.into()), Some(100));
    let cache = PoolTransactionCache::new();
    cache.set_prepared(Arc::clone(&prepared));
    let (_template_sender, template_rx) = watch::channel(Some(Arc::clone(&prepared)));
    let (ctx, mut emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let authority = test_sv2_authority();
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let connection_limit = Arc::new(Semaphore::new(3));
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::clone(&connection_limit),
        cache,
        Some(MergeMiningCommitment::empty()),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));
    let mut mining = TestSv2Client::connect(address, authority.public_key).await;
    mining
        .send(
            encode_message(
                test_sv2_setup(Protocol::MiningProtocol, 2),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
        )
        .await;
    mining.receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS).await;
    mining
        .negotiate_extensions(1, &[LARGE_TEMPLATES_EXTENSION])
        .await;
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    mining
        .send(
            encode_message(
                OpenExtendedMiningChannel {
                    request_id: 1,
                    user_identity: identity.as_str().try_into().unwrap(),
                    nominal_hash_rate: 1.0,
                    max_target: U256::new(&[0xff; 32]).unwrap(),
                    min_extranonce_size: 8,
                },
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            )
            .unwrap(),
        )
        .await;
    let mut open_payload = mining
        .receive(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    let open = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    let extranonce_prefix = open.extranonce_prefix.as_bytes().to_vec();

    let mut declarator = TestSv2Client::connect(address, authority.public_key).await;
    declarator
        .send(
            encode_message(
                test_sv2_setup(Protocol::JobDeclarationProtocol, 1),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
        )
        .await;
    declarator
        .receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    declarator
        .negotiate_extensions(1, &[LARGE_TEMPLATES_EXTENSION])
        .await;
    declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 2,
                    user_identifier: "miner".try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let token = allocated.mining_job_token.as_bytes().to_vec();
    let selected: bitcoin::Transaction =
        deserialize(&hex::decode(bch_template_transaction(1).data).unwrap()).unwrap();
    // Sixteen tokens, the most one tree holds, each leaf paying the miner
    // with the job's donation and fee: their 3,830-byte disclosure makes
    // the declaration longer than the listener's 4,096-byte reads.
    let terms = ShareCommitment::from_mining_job_token(
        &token,
        payout.clone().into(),
        p2poolv2_wallet::share_owner::ShareOwner::CashP2pkh([0x22; 20]),
    )
    .unwrap();
    let split = token_split(
        &terms.donation_address,
        terms.donation,
        &terms.fee_address,
        terms.fee,
    )
    .unwrap();
    let sixteen_tokens = TokenSet::new(
        (1..=16u8)
            .map(|category| MergeMinedToken {
                category: [category; 32],
                lock_hash: [0x51; 32],
                state_hash: [category; 32],
                target_bits: 0x207f_ffff,
                max_height: 16,
            })
            .collect(),
    )
    .unwrap();
    let leaves = sixteen_tokens.miner_job(payout.script_pubkey().as_bytes(), split);
    let excess_data = leaves.disclosure().encode();
    assert_eq!(excess_data.len(), 3_830);
    let (mut custom_bytes, declared) = test_bch_custom_job_with_leaves(
        Arc::clone(&prepared),
        token.clone(),
        vec![selected.clone()],
        true,
        prepared.template().coinbasevalue,
        leaves.commitment,
        leaves.disclosure(),
    );
    let declaration = declared.declaration.unwrap();
    let wtxid = selected.compute_wtxid().to_byte_array();
    declarator
        .send(
            encode_message(
                DeclareMiningJob {
                    request_id: 3,
                    mining_job_token: B0255::new(&token).unwrap(),
                    version: declaration.version,
                    coinbase_tx_prefix: B064K::new(&declaration.prefix).unwrap(),
                    coinbase_tx_suffix: B064K::new(&declaration.suffix).unwrap(),
                    wtxid_list: Seq064K::new(vec![U256::new(&wtxid).unwrap()]).unwrap(),
                    excess_data: B064K::new(&excess_data).unwrap(),
                },
                MESSAGE_TYPE_DECLARE_MINING_JOB,
            )
            .unwrap(),
        )
        .await;
    let mut missing_payload = declarator
        .receive(MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS)
        .await;
    let missing = ProvideMissingTransactions::from_bytes(&mut missing_payload).unwrap();
    assert_eq!(missing.request_id, 3);
    assert_eq!(missing.unknown_tx_position_list.as_slice(), &[0]);
    let transaction_bytes = serialize(&selected);
    declarator
        .send(
            encode_message(
                ProvideMissingTransactionsSuccess {
                    request_id: 3,
                    transaction_list: Seq064K::new(vec![B016M::new(&transaction_bytes).unwrap()])
                        .unwrap(),
                },
                MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
            )
            .unwrap(),
        )
        .await;
    let mut accepted_payload = declarator
        .receive(MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS)
        .await;
    let declared = DeclareMiningJobSuccess::from_bytes(&mut accepted_payload).unwrap();
    let new_token = declared.new_mining_job_token.as_bytes().to_vec();
    let mut custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    custom.token = B0255::new(&new_token).unwrap();
    let custom_frame = encode_message(custom.clone(), MESSAGE_TYPE_SET_CUSTOM_MINING_JOB).unwrap();
    mining.send(custom_frame.clone()).await;
    let mut installed_payload = mining
        .receive(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS)
        .await;
    let installed = SetCustomMiningJobSuccess::from_bytes(&mut installed_payload).unwrap();
    assert_eq!(installed.request_id, custom.request_id);
    mining.send(custom_frame).await;
    let mut replay_payload = mining
        .receive(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR)
        .await;
    let replay = SetCustomMiningJobError::from_bytes(&mut replay_payload).unwrap();
    assert_eq!(
        replay.error_code.as_utf8_or_hex(),
        "invalid-mining-job-token"
    );
    let header = test_bch_solve_custom_job(&custom, &extranonce_prefix);
    mining
        .send(
            encode_message(
                SubmitSharesExtended {
                    channel_id: 1,
                    sequence_number: 1,
                    job_id: installed.job_id,
                    nonce: header.nonce,
                    ntime: header.time,
                    version: custom.version,
                    extranonce: B032::new(&[0; 8]).unwrap(),
                },
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .unwrap(),
        )
        .await;
    let mut submitted_payload = mining.receive(MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).await;
    let submitted = SubmitSharesSuccess::from_bytes(&mut submitted_payload).unwrap();
    assert_eq!(submitted.last_sequence_number, 1);
    let emission = emissions.try_recv().unwrap();
    assert_eq!(emission.header, header);
    assert_eq!(
        emission.blocktemplate.transactions[0].txid,
        selected.compute_txid().to_string()
    );
    let share = ShareHeader::from_commitment_and_header(
        emission.share_commitment,
        emission.header,
        u64::from(emission.blocktemplate.height),
        emission.coinbase_proof,
    );
    assert_eq!(
        share
            .coinbase_proof
            .merkle_root(&share, &emission.template_merkle_branches)
            .unwrap(),
        header.merkle_root
    );

    // The declarator pushes the same solution, as sv2-spec 6.4.9 asks of a
    // Full-Template client. The node rebuilds the block from the
    // declaration, submits it, and keeps the connection: its next request
    // is answered.
    let mut full_extranonce = extranonce_prefix.clone();
    full_extranonce.extend([0; 8]);
    let prev_hash = header.prev_blockhash.to_byte_array();
    declarator
        .send(
            encode_message(
                PushSolution {
                    extranonce: B032::new(&full_extranonce).unwrap(),
                    prev_hash: U256::from(&prev_hash),
                    nonce: header.nonce,
                    ntime: header.time,
                    nbits: header.bits.to_consensus(),
                    version: custom.version,
                },
                MESSAGE_TYPE_PUSH_SOLUTION,
            )
            .unwrap(),
        )
        .await;
    declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 5,
                    user_identifier: "miner".try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;

    let mut private_declarator = TestSv2Client::connect(address, authority.public_key).await;
    private_declarator
        .send(
            encode_message(
                test_sv2_setup(Protocol::JobDeclarationProtocol, 0),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
        )
        .await;
    private_declarator
        .receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    private_declarator
        .negotiate_extensions(1, &[LARGE_TEMPLATES_EXTENSION])
        .await;
    private_declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 4,
                    user_identifier: "miner".try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = private_declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let private_tx = deserialize(&hex::decode(bch_template_transaction(9).data).unwrap()).unwrap();
    let (mut private_bytes, _) = test_bch_custom_job(
        Arc::clone(&prepared),
        allocated.mining_job_token.as_bytes().to_vec(),
        vec![private_tx],
        false,
        prepared.template().coinbasevalue,
    );
    let private = SetCustomMiningJob::from_bytes(&mut private_bytes).unwrap();
    mining
        .send(encode_message(private.clone(), MESSAGE_TYPE_SET_CUSTOM_MINING_JOB).unwrap())
        .await;
    let mut installed_payload = mining
        .receive(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS)
        .await;
    let installed = SetCustomMiningJobSuccess::from_bytes(&mut installed_payload).unwrap();
    let private_header = test_bch_solve_custom_job(&private, &extranonce_prefix);
    mining
        .send(
            encode_message(
                SubmitSharesExtended {
                    channel_id: 1,
                    sequence_number: 2,
                    job_id: installed.job_id,
                    nonce: private_header.nonce,
                    ntime: private_header.time,
                    version: private.version,
                    extranonce: B032::new(&[0; 8]).unwrap(),
                },
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .unwrap(),
        )
        .await;
    let mut submitted_payload = mining.receive(MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).await;
    let submitted = SubmitSharesSuccess::from_bytes(&mut submitted_payload).unwrap();
    assert_eq!(submitted.last_sequence_number, 2);
    let emission = emissions.try_recv().unwrap();
    assert_eq!(emission.header, private_header);
    assert!(emission.blocktemplate.transactions.is_empty());
    assert_ne!(
        emission.template_merkle_branches[0].as_byte_array(),
        selected.compute_txid().as_byte_array()
    );
    let share = ShareHeader::from_commitment_and_header(
        emission.share_commitment,
        emission.header,
        u64::from(emission.blocktemplate.height),
        emission.coinbase_proof,
    );
    assert_eq!(
        share
            .coinbase_proof
            .merkle_root(&share, &emission.template_merkle_branches)
            .unwrap(),
        private_header.merkle_root
    );
    let received = rpc.received_requests().await.unwrap();
    assert_eq!(received.len(), if cfg!(feature = "sim") { 1 } else { 3 });
    let proposal: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(proposal["params"][0]["mode"], "proposal");
    // The pushed block is the share's block, byte for byte.
    let submitted = received[1..]
        .iter()
        .map(|request| serde_json::from_slice::<serde_json::Value>(&request.body).unwrap())
        .map(|body| body["params"][0].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    if !cfg!(feature = "sim") {
        assert_eq!(submitted.len(), 2);
        assert_eq!(submitted[0], submitted[1]);
        let block: bitcoin::Block = deserialize(&hex::decode(&submitted[1]).unwrap()).unwrap();
        assert_eq!(block.header, header);
    }
    drop(mining);
    drop(declarator);
    drop(private_declarator);
    shutdown_sender.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let permits = timeout(
        Duration::from_secs(5),
        connection_limit.acquire_many_owned(3),
    )
    .await
    .unwrap()
    .unwrap();
    drop(permits);
}

/// A client that knows nothing of P2Pool's coinbase builds its jobs from
/// `RequestPayoutOutputs.Success` alone, in both Job Declaration modes: the
/// reply's outputs, version, sequence and lock time, with its own scriptSig
/// prefix and transactions. Each job is installed and mines a share.
#[tokio::test]
async fn a_standard_client_mines_on_requested_payout_outputs_in_both_modes() {
    let rpc = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "getblocktemplate"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 0})),
        )
        .expect(1)
        .mount(&rpc)
        .await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 1})),
        )
        .expect(if cfg!(feature = "sim") { 0 } else { 1 })
        .mount(&rpc)
        .await;
    // A node taking a 1% donation and a 1% fee, both in the outputs' terms.
    let fee_address = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0xfe; 20]),
        Network::Regtest,
    );
    let prepared = test_bch_prepared_with_cuts(Some(100), Some(fee_address.into()), Some(100));
    let template = prepared.template();
    let cache = PoolTransactionCache::new();
    cache.set_prepared(Arc::clone(&prepared));
    let (_template_sender, template_rx) = watch::channel(Some(Arc::clone(&prepared)));
    let (ctx, mut emissions, _dirs) = test_bch_stratum_context(&rpc.uri()).await;
    let authority = test_sv2_authority();
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let connection_limit = Arc::new(Semaphore::new(3));
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::clone(&connection_limit),
        cache,
        Some(MergeMiningCommitment::empty()),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    // One identity for the channel and both declarators; the node's
    // configured share address owns the shares.
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let mut mining = TestSv2Client::connect(address, authority.public_key).await;
    mining
        .send(
            encode_message(
                test_sv2_setup(Protocol::MiningProtocol, 2),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
        )
        .await;
    mining.receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS).await;
    mining
        .negotiate_extensions(1, &[LARGE_TEMPLATES_EXTENSION])
        .await;
    mining
        .send(
            encode_message(
                OpenExtendedMiningChannel {
                    request_id: 1,
                    user_identity: identity.as_str().try_into().unwrap(),
                    nominal_hash_rate: 1.0,
                    max_target: U256::new(&[0xff; 32]).unwrap(),
                    min_extranonce_size: 8,
                },
                MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            )
            .unwrap(),
        )
        .await;
    let mut open_payload = mining
        .receive(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    let open = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload).unwrap();
    let extranonce_prefix = open.extranonce_prefix.as_bytes().to_vec();
    let extensions = encode_extension_frame(
        EXTENSIONS_NEGOTIATION,
        REQUEST_EXTENSIONS,
        false,
        &extensions_payload(1, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION]),
    )
    .unwrap();
    // The client's own scriptSig head, which P2Pool never chose.
    let head = test_declared_script_head(template.height);

    let mut declarator = TestSv2Client::connect(address, authority.public_key).await;
    declarator
        .send_pair(
            encode_message(
                test_sv2_setup(Protocol::JobDeclarationProtocol, 1),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
            extensions.clone(),
        )
        .await;
    declarator
        .receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    assert_eq!(
        declarator
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS_SUCCESS)
            .await,
        extensions_payload(1, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION])
    );
    declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 2,
                    user_identifier: identity.as_str().try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let token = allocated.mining_job_token.as_bytes().to_vec();
    declarator
        .send(
            encode_extension_frame(
                PAYOUT_OUTPUTS_EXTENSION,
                REQUEST_PAYOUT_OUTPUTS,
                false,
                &test_payout_outputs_request(3, &token, template, template.coinbasevalue, &head),
            )
            .unwrap(),
        )
        .await;
    let mut success_payload = declarator
        .receive_extension(PAYOUT_OUTPUTS_EXTENSION, REQUEST_PAYOUT_OUTPUTS_SUCCESS)
        .await;
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut success_payload).unwrap();
    assert_eq!(success.request_id, 3);
    assert_eq!(success.flags, EXACT_OUTPUTS);
    assert_eq!(
        success.coinbase_prefix.as_bytes(),
        test_declared_script_prefix(template.height)
    );
    let selected: bitcoin::Transaction =
        deserialize(&hex::decode(bch_template_transaction(1).data).unwrap()).unwrap();
    let mut custom_bytes = test_custom_job_from_payout_outputs(
        &success,
        &token,
        template,
        std::slice::from_ref(&selected),
    );
    let mut custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    let (coinbase_prefix, coinbase_suffix) = test_declared_coinbase_parts(&custom);
    let wtxid = selected.compute_wtxid().to_byte_array();
    declarator
        .send(
            encode_message(
                DeclareMiningJob {
                    request_id: 4,
                    mining_job_token: B0255::new(&token).unwrap(),
                    version: custom.version,
                    coinbase_tx_prefix: B064K::new(&coinbase_prefix).unwrap(),
                    coinbase_tx_suffix: B064K::new(&coinbase_suffix).unwrap(),
                    wtxid_list: Seq064K::new(vec![U256::new(&wtxid).unwrap()]).unwrap(),
                    excess_data: B064K::new(&[]).unwrap(),
                },
                MESSAGE_TYPE_DECLARE_MINING_JOB,
            )
            .unwrap(),
        )
        .await;
    declarator
        .receive(MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS)
        .await;
    let transaction_bytes = serialize(&selected);
    declarator
        .send(
            encode_message(
                ProvideMissingTransactionsSuccess {
                    request_id: 4,
                    transaction_list: Seq064K::new(vec![B016M::new(&transaction_bytes).unwrap()])
                        .unwrap(),
                },
                MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
            )
            .unwrap(),
        )
        .await;
    let mut accepted_payload = declarator
        .receive(MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS)
        .await;
    let accepted = DeclareMiningJobSuccess::from_bytes(&mut accepted_payload).unwrap();
    let new_token = accepted.new_mining_job_token.as_bytes().to_vec();
    custom.token = B0255::new(&new_token).unwrap();
    mining
        .send(encode_message(custom.clone(), MESSAGE_TYPE_SET_CUSTOM_MINING_JOB).unwrap())
        .await;
    let mut installed_payload = mining
        .receive(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS)
        .await;
    let installed = SetCustomMiningJobSuccess::from_bytes(&mut installed_payload).unwrap();
    let header = test_bch_solve_custom_job(&custom, &extranonce_prefix);
    mining
        .send(
            encode_message(
                SubmitSharesExtended {
                    channel_id: 1,
                    sequence_number: 1,
                    job_id: installed.job_id,
                    nonce: header.nonce,
                    ntime: header.time,
                    version: custom.version,
                    extranonce: B032::new(&[0; 8]).unwrap(),
                },
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .unwrap(),
        )
        .await;
    let mut submitted_payload = mining.receive(MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).await;
    let submitted = SubmitSharesSuccess::from_bytes(&mut submitted_payload).unwrap();
    assert_eq!(submitted.last_sequence_number, 1);
    let emission = emissions.try_recv().unwrap();
    assert_eq!(emission.header, header);
    assert_eq!(
        emission.blocktemplate.transactions[0].txid,
        selected.compute_txid().to_string()
    );
    let share = ShareHeader::from_commitment_and_header(
        emission.share_commitment,
        emission.header,
        u64::from(emission.blocktemplate.height),
        emission.coinbase_proof,
    );
    assert_eq!(
        share
            .coinbase_proof
            .merkle_root(&share, &emission.template_merkle_branches)
            .unwrap(),
        header.merkle_root
    );

    let mut private_declarator = TestSv2Client::connect(address, authority.public_key).await;
    private_declarator
        .send_pair(
            encode_message(
                test_sv2_setup(Protocol::JobDeclarationProtocol, 0),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
            extensions,
        )
        .await;
    private_declarator
        .receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    assert_eq!(
        private_declarator
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS_SUCCESS)
            .await,
        extensions_payload(1, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION])
    );
    private_declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 5,
                    user_identifier: identity.as_str().try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = private_declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let private_token = allocated.mining_job_token.as_bytes().to_vec();
    private_declarator
        .send(
            encode_extension_frame(
                PAYOUT_OUTPUTS_EXTENSION,
                REQUEST_PAYOUT_OUTPUTS,
                false,
                &test_payout_outputs_request(
                    6,
                    &private_token,
                    template,
                    template.coinbasevalue,
                    &head,
                ),
            )
            .unwrap(),
        )
        .await;
    let mut success_payload = private_declarator
        .receive_extension(PAYOUT_OUTPUTS_EXTENSION, REQUEST_PAYOUT_OUTPUTS_SUCCESS)
        .await;
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut success_payload).unwrap();
    assert_eq!(success.request_id, 6);
    let private_tx: bitcoin::Transaction =
        deserialize(&hex::decode(bch_template_transaction(9).data).unwrap()).unwrap();
    let mut private_bytes =
        test_custom_job_from_payout_outputs(&success, &private_token, template, &[private_tx]);
    let private = SetCustomMiningJob::from_bytes(&mut private_bytes).unwrap();
    mining
        .send(encode_message(private.clone(), MESSAGE_TYPE_SET_CUSTOM_MINING_JOB).unwrap())
        .await;
    let mut installed_payload = mining
        .receive(MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_SUCCESS)
        .await;
    let installed = SetCustomMiningJobSuccess::from_bytes(&mut installed_payload).unwrap();
    let private_header = test_bch_solve_custom_job(&private, &extranonce_prefix);
    mining
        .send(
            encode_message(
                SubmitSharesExtended {
                    channel_id: 1,
                    sequence_number: 2,
                    job_id: installed.job_id,
                    nonce: private_header.nonce,
                    ntime: private_header.time,
                    version: private.version,
                    extranonce: B032::new(&[0; 8]).unwrap(),
                },
                MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            )
            .unwrap(),
        )
        .await;
    let mut submitted_payload = mining.receive(MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).await;
    let submitted = SubmitSharesSuccess::from_bytes(&mut submitted_payload).unwrap();
    assert_eq!(submitted.last_sequence_number, 2);
    let emission = emissions.try_recv().unwrap();
    assert_eq!(emission.header, private_header);
    assert!(emission.blocktemplate.transactions.is_empty());
    let share = ShareHeader::from_commitment_and_header(
        emission.share_commitment,
        emission.header,
        u64::from(emission.blocktemplate.height),
        emission.coinbase_proof,
    );
    assert_eq!(
        share
            .coinbase_proof
            .merkle_root(&share, &emission.template_merkle_branches)
            .unwrap(),
        private_header.merkle_root
    );
    drop(mining);
    drop(declarator);
    drop(private_declarator);
    shutdown_sender.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    let permits = timeout(
        Duration::from_secs(5),
        connection_limit.acquire_many_owned(3),
    )
    .await
    .unwrap()
    .unwrap();
    drop(permits);
}

/// When the share new tokens are anchored on changes, a connection that
/// negotiated the extension is told, a request on a token from before gets
/// `stale-payout-outputs`, and a token allocated after gets its outputs.
#[tokio::test]
async fn a_moved_anchor_pushes_payout_outputs_stale_and_refuses_earlier_tokens() {
    let prepared = test_bch_prepared();
    let template = prepared.template();
    let cache = PoolTransactionCache::new();
    cache.set_prepared(Arc::clone(&prepared));
    let (template_sender, template_rx) = watch::channel(Some(Arc::clone(&prepared)));
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let authority = test_sv2_authority();
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(1)),
        cache.clone(),
        Some(MergeMiningCommitment::empty()),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let head = test_declared_script_head(template.height);
    let mut declarator = TestSv2Client::connect(address, authority.public_key).await;
    declarator
        .send_pair(
            encode_message(
                test_sv2_setup(Protocol::JobDeclarationProtocol, 0),
                MESSAGE_TYPE_SETUP_CONNECTION,
            )
            .unwrap(),
            encode_extension_frame(
                EXTENSIONS_NEGOTIATION,
                REQUEST_EXTENSIONS,
                false,
                &extensions_payload(1, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION]),
            )
            .unwrap(),
        )
        .await;
    declarator
        .receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS)
        .await;
    declarator
        .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS_SUCCESS)
        .await;
    declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 2,
                    user_identifier: identity.as_str().try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let earlier_token = allocated.mining_job_token.as_bytes().to_vec();

    // A new share arrives under the same template, as the notifier
    // publishes it: the token cache first, then the template watch.
    let moved = test_bch_prepared_on_anchor(BlockHash::from_byte_array([0x44; 32]));
    cache.set_prepared(Arc::clone(&moved));
    template_sender.send(Some(moved)).unwrap();

    assert!(
        declarator
            .receive_extension(PAYOUT_OUTPUTS_EXTENSION, PAYOUT_OUTPUTS_STALE)
            .await
            .is_empty()
    );
    declarator
        .send(
            encode_extension_frame(
                PAYOUT_OUTPUTS_EXTENSION,
                REQUEST_PAYOUT_OUTPUTS,
                false,
                &test_payout_outputs_request(
                    3,
                    &earlier_token,
                    template,
                    template.coinbasevalue,
                    &head,
                ),
            )
            .unwrap(),
        )
        .await;
    let mut error_payload = declarator
        .receive_extension(PAYOUT_OUTPUTS_EXTENSION, REQUEST_PAYOUT_OUTPUTS_ERROR)
        .await;
    let error = RequestPayoutOutputsError::from_bytes(&mut error_payload).unwrap();
    assert_eq!(error.request_id, 3);
    assert_eq!(error.error_code.as_utf8_or_hex(), STALE_PAYOUT_OUTPUTS);
    declarator
        .send(
            encode_message(
                AllocateMiningJobToken {
                    request_id: 4,
                    user_identifier: identity.as_str().try_into().unwrap(),
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
            .unwrap(),
        )
        .await;
    let mut allocation_payload = declarator
        .receive(MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS)
        .await;
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocation_payload).unwrap();
    let later_token = allocated.mining_job_token.as_bytes().to_vec();
    declarator
        .send(
            encode_extension_frame(
                PAYOUT_OUTPUTS_EXTENSION,
                REQUEST_PAYOUT_OUTPUTS,
                false,
                &test_payout_outputs_request(
                    5,
                    &later_token,
                    template,
                    template.coinbasevalue,
                    &head,
                ),
            )
            .unwrap(),
        )
        .await;
    let mut success_payload = declarator
        .receive_extension(PAYOUT_OUTPUTS_EXTENSION, REQUEST_PAYOUT_OUTPUTS_SUCCESS)
        .await;
    let success = RequestPayoutOutputsSuccess::from_bytes(&mut success_payload).unwrap();
    assert_eq!(success.request_id, 5);
    drop(declarator);
    shutdown_sender.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn disconnect_releases_the_authorized_worker_and_connection_permit() {
    let stats_dir = tempfile::tempdir().unwrap();
    let metrics = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, _store_dir) = setup_test_chain_store_handle(true).await;
    let (emissions_tx, _emissions_rx) = mpsc::channel(10);
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new("http://127.0.0.1:1", "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        // P2Poolv2 mode never queues a Hydrapool PPLNS share.
        pplns_shares_tx: mpsc::channel(10).0,
        network: Network::Signet,
        metrics: metrics.clone(),
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: Some(make_test_share_address(1, Network::Signet)),
        share_chain: Chain::Bitcoin,
        bch_share_network: None,
        cash_share: None,
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    let mut listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        None,
    )));
    let connection_limit = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&connection_limit).acquire_owned().await.unwrap();
    let (_template_sender, template_rx) = watch::channel(None);
    let (_shutdown_sender, shutdown_rx) = watch::channel(());
    let connection = tokio::spawn(handle_connection(
        stream,
        peer,
        permit,
        Arc::clone(&registry),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        None,
        None,
        shutdown_rx,
    ));
    let setup = encode_message(
        SetupConnection {
            protocol: Protocol::MiningProtocol,
            min_version: 2,
            max_version: 2,
            flags: 0,
            endpoint_host: "localhost".try_into().unwrap(),
            endpoint_port: address.port(),
            vendor: "p2poolv2".try_into().unwrap(),
            hardware_version: "test".try_into().unwrap(),
            firmware: "test".try_into().unwrap(),
            device_id: "".try_into().unwrap(),
        },
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
    .unwrap();
    client.write_all(&setup).await.unwrap();
    let payout = "tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d";
    let username = format!("{payout}.rig1");
    let open = encode_message(
        OpenExtendedMiningChannel {
            request_id: 1,
            user_identity: username.as_str().try_into().unwrap(),
            nominal_hash_rate: 1.0,
            max_target: U256::new(&[0xff; 32]).unwrap(),
            min_extranonce_size: 8,
        },
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
    )
    .unwrap();
    client.write_all(&open).await.unwrap();
    let mut decoder = Sv2Connection::new(registry);
    timeout(Duration::from_secs(5), async {
        let mut opened = false;
        let mut buffer = [0u8; 512];
        while !opened {
            let count = client.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            opened = decoder
                .decode(&buffer[..count])
                .unwrap()
                .iter()
                .any(|message| {
                    message.message_type == MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
                });
        }
    })
    .await
    .unwrap();
    assert!(metrics.get_metrics().await.users[payout].workers["rig1"].active);
    drop(client);
    timeout(Duration::from_secs(5), connection)
        .await
        .unwrap()
        .unwrap();
    assert!(!metrics.get_metrics().await.users[payout].workers["rig1"].active);
    assert_eq!(connection_limit.available_permits(), 1);
}

#[test]
fn reading_the_current_template_leaves_it_for_next_template() {
    let (sender, receiver): (_, TemplateReceiver) = watch::channel(None);
    sender.send(None).unwrap();
    assert!(current_template(Some(&receiver)).is_none());
    assert!(receiver.has_changed().unwrap());
}

/// A Mining connection, set up, on a registry with no template.
fn mining_connection() -> Sv2Connection {
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(registry);
    let mut setup = binary_sv2::to_bytes(test_sv2_setup(Protocol::MiningProtocol, 0)).unwrap();
    connection
        .handle_message(
            common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION,
            &mut setup,
        )
        .unwrap();
    connection
}

/// `message` as the node decodes it from a client's frame.
fn received<T>(message: T, message_type: u8) -> Sv2Message
where
    T: binary_sv2::Serialize + binary_sv2::GetSize,
{
    Sv2Message {
        channel_message: false,
        extension_type: 0,
        message_type,
        payload: binary_sv2::to_bytes(message).unwrap(),
    }
}

/// Three token requests that arrive in one read are answered in turn: while
/// the client has not read the first answer, the second request is not
/// handled. Once it reads, all three are answered in their order.
#[tokio::test]
async fn an_answer_is_written_before_the_next_request_is_handled() {
    const PAYEES: u32 = 100;
    let cache = PoolTransactionCache::new();
    cache.set_prepared(test_bch_prepared_with_payee_count(PAYEES));
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        cache,
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(Arc::clone(&registry));
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
    connection
        .handle_message(
            common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION,
            &mut setup,
        )
        .unwrap();
    assert!(connection.grant_large_templates());
    connection.negotiated();
    let requests = (1..=3)
        .map(|request_id| {
            received(
                AllocateMiningJobToken {
                    user_identifier: "miner".try_into().unwrap(),
                    request_id,
                },
                MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
            )
        })
        .collect::<Vec<_>>();
    // Room for a part of one answer, which pays 100 payees.
    let (mut writer, mut client) = tokio::io::duplex(1_024);
    let (_shutdown_sender, mut shutdown) = watch::channel(());
    let mut sent = Vec::new();
    {
        let answering = answer_in_turn(
            &mut connection,
            None,
            None,
            None,
            requests,
            None,
            &mut writer,
            &mut shutdown,
        );
        tokio::pin!(answering);

        assert!(
            timeout(Duration::from_millis(200), &mut answering)
                .await
                .is_err()
        );
        assert_eq!(registry.lock().unwrap().token_count(), 1);

        let goes_on = loop {
            tokio::select! {
                goes_on = &mut answering => break goes_on,
                count = client.read_buf(&mut sent) => assert!(count.unwrap() > 0),
            }
        };
        assert_eq!(goes_on, Ok(true));
    }
    assert_eq!(registry.lock().unwrap().token_count(), 3);
    drop(writer);
    client.read_to_end(&mut sent).await.unwrap();
    let mut answered = Vec::new();
    let mut rest = sent.as_slice();
    while !rest.is_empty() {
        assert_eq!(rest[2], MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS);
        let length = u32::from_le_bytes([rest[3], rest[4], rest[5], 0]) as usize;
        let mut payload = rest[6..6 + length].to_vec();
        let answer = AllocateMiningJobTokenSuccess::from_bytes(&mut payload).unwrap();
        answered.push(answer.request_id);
        rest = &rest[6 + length..];
    }
    assert_eq!(answered, [1, 2, 3]);
}

/// Two shares arrive in one read from a miner that is gone when the node
/// answers the first. The node takes both.
#[tokio::test]
async fn a_share_behind_an_answer_that_cannot_be_written_is_taken() {
    let (ctx, mut emissions, _directories) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let (_template_sender, template_rx) = watch::channel(Some(test_bch_prepared()));
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut connection = mining_connection();
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let opened = handle_messages(
        &mut connection,
        Some(&mut channels),
        Some(&template_rx),
        None,
        vec![received(
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        )],
    )
    .await
    .unwrap();
    assert_eq!(
        opened[0][2],
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    let mut opened_payload = opened[0][6..].to_vec();
    let channel = OpenExtendedMiningChannelSuccess::from_bytes(&mut opened_payload).unwrap();
    let job_frame = opened
        .iter()
        .find(|frame| frame[2] == MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB)
        .unwrap();
    let mut job_payload = job_frame[6..].to_vec();
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let tracked = tracker.get_job(tracker.get_latest_job_id()).unwrap();
    let extranonce_prefix = hex::encode(channel.extranonce_prefix.as_bytes());
    let first = crate::test_utils::solve_job(&tracked, &extranonce_prefix, "0000000000000000");
    let second = crate::test_utils::solve_job(&tracked, &extranonce_prefix, "0000000000000001");
    let submissions = vec![
        received(
            SubmitSharesExtended {
                channel_id: channel.channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: first.header.nonce,
                ntime: first.header.time,
                version: job.version,
                extranonce: B032::new(&[0; 8]).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        ),
        received(
            SubmitSharesExtended {
                channel_id: channel.channel_id,
                sequence_number: 2,
                job_id: job.job_id,
                nonce: second.header.nonce,
                ntime: second.header.time,
                version: job.version,
                extranonce: B032::new(&[0, 0, 0, 0, 0, 0, 0, 1]).unwrap(),
            },
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        ),
    ];
    let (mut writer, client) = tokio::io::duplex(1_024);
    drop(client);
    let (_shutdown_sender, mut shutdown) = watch::channel(());

    let goes_on = answer_in_turn(
        &mut connection,
        Some(&mut channels),
        Some(&template_rx),
        None,
        submissions,
        None,
        &mut writer,
        &mut shutdown,
    )
    .await;

    assert_eq!(goes_on, Ok(false));
    assert_eq!(emissions.try_recv().unwrap().header, first.header);
    assert_eq!(emissions.try_recv().unwrap().header, second.header);
}

/// A declarator asks for two tokens and pushes a solution in one read, and is
/// gone when the node answers the first request. The second request gets no
/// token, and the block goes to the Bitcoin node. The `sim` feature submits
/// no blocks.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_solution_behind_an_answer_that_cannot_be_written_is_submitted() {
    let bitcoin_node = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_partial_json(
            serde_json::json!({"method": "submitblock"}),
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 1})),
        )
        .expect(1)
        .mount(&bitcoin_node)
        .await;
    let (ctx, _emissions, _directories) = test_bch_stratum_context(&bitcoin_node.uri()).await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = test_bch_prepared();
    let cache = PoolTransactionCache::new();
    cache.set_prepared(Arc::clone(&prepared));
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        cache,
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(Arc::clone(&registry));
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 1)).unwrap();
    connection
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    assert!(connection.grant_large_templates());
    connection.negotiated();
    let allocated = connection.on_allocate(1, "miner", None).unwrap();
    let mut allocated_payload = allocated[0][6..].to_vec();
    let allocated = AllocateMiningJobTokenSuccess::from_bytes(&mut allocated_payload).unwrap();
    let token = allocated.mining_job_token.as_bytes().to_vec();
    let selected: bitcoin::Transaction =
        deserialize(&hex::decode(bch_template_transaction(1).data).unwrap()).unwrap();
    let (mut custom_bytes, declared) = test_bch_custom_job(
        Arc::clone(&prepared),
        token.clone(),
        vec![selected.clone()],
        true,
        prepared.template().coinbasevalue,
    );
    let declaration = declared.declaration.unwrap();
    let excess_data = declaration.disclosure.encode();
    let wtxid = selected.compute_wtxid().to_byte_array();
    let mut declare = binary_sv2::to_bytes(DeclareMiningJob {
        request_id: 2,
        mining_job_token: B0255::new(&token).unwrap(),
        version: declaration.version,
        coinbase_tx_prefix: B064K::new(&declaration.prefix).unwrap(),
        coinbase_tx_suffix: B064K::new(&declaration.suffix).unwrap(),
        wtxid_list: Seq064K::new(vec![U256::new(&wtxid).unwrap()]).unwrap(),
        excess_data: B064K::new(&excess_data).unwrap(),
    })
    .unwrap();
    connection
        .handle_message(MESSAGE_TYPE_DECLARE_MINING_JOB, &mut declare)
        .unwrap();
    let transaction = serialize(&selected);
    let mut provide = binary_sv2::to_bytes(ProvideMissingTransactionsSuccess {
        request_id: 2,
        transaction_list: Seq064K::new(vec![B016M::new(&transaction).unwrap()]).unwrap(),
    })
    .unwrap();
    let accepted = connection
        .handle_message(
            MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
            &mut provide,
        )
        .unwrap();
    assert_eq!(accepted[0][2], MESSAGE_TYPE_DECLARE_MINING_JOB_SUCCESS);
    let custom = SetCustomMiningJob::from_bytes(&mut custom_bytes).unwrap();
    let extranonce_prefix = [0x11; 4];
    let header = test_bch_solve_custom_job(&custom, &extranonce_prefix);
    let mut extranonce = extranonce_prefix.to_vec();
    extranonce.extend([0; 8]);
    let prev_hash = header.prev_blockhash.to_byte_array();
    let messages = vec![
        received(
            AllocateMiningJobToken {
                user_identifier: "miner".try_into().unwrap(),
                request_id: 3,
            },
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        ),
        received(
            AllocateMiningJobToken {
                user_identifier: "miner".try_into().unwrap(),
                request_id: 4,
            },
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        ),
        received(
            PushSolution {
                extranonce: B032::new(&extranonce).unwrap(),
                prev_hash: U256::from(&prev_hash),
                nonce: header.nonce,
                ntime: header.time,
                nbits: header.bits.to_consensus(),
                version: custom.version,
            },
            MESSAGE_TYPE_PUSH_SOLUTION,
        ),
    ];
    let (mut writer, client) = tokio::io::duplex(1_024);
    drop(client);
    let (_shutdown_sender, mut shutdown) = watch::channel(());

    let goes_on = answer_in_turn(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        messages,
        None,
        &mut writer,
        &mut shutdown,
    )
    .await;

    assert_eq!(goes_on, Ok(false));
    // The declared token and the one of the first request.
    assert_eq!(registry.lock().unwrap().token_count(), 2);
    bitcoin_node.verify().await;
}

/// A client that stays connected and does not read holds its later messages
/// up for one `WRITE_TIMEOUT`. After it they are handled without an answer:
/// the second request gets no token, and the last message is refused.
#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_read_holds_its_messages_up_for_one_write() {
    let cache = PoolTransactionCache::new();
    cache.set_prepared(test_bch_prepared());
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        cache,
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(Arc::clone(&registry));
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
    connection
        .handle_message(
            common_messages_sv2::MESSAGE_TYPE_SETUP_CONNECTION,
            &mut setup,
        )
        .unwrap();
    assert!(connection.grant_large_templates());
    connection.negotiated();
    let messages = vec![
        received(
            AllocateMiningJobToken {
                user_identifier: "miner".try_into().unwrap(),
                request_id: 1,
            },
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        ),
        received(
            AllocateMiningJobToken {
                user_identifier: "miner".try_into().unwrap(),
                request_id: 2,
            },
            MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        ),
        Sv2Message {
            channel_message: false,
            extension_type: 0x7FFF,
            message_type: 0,
            payload: Vec::new(),
        },
    ];
    let (mut writer, _unread) = tokio::io::duplex(1);
    let (_shutdown_sender, mut shutdown) = watch::channel(());
    let began = Instant::now();

    let answered = answer_in_turn(
        &mut connection,
        None,
        None,
        None,
        messages,
        None,
        &mut writer,
        &mut shutdown,
    )
    .await;

    assert_eq!(
        answered,
        Err("unsupported Stratum V2 extension 0x7fff".to_string())
    );
    assert_eq!(began.elapsed(), WRITE_TIMEOUT);
    assert_eq!(registry.lock().unwrap().token_count(), 1);
}

/// An error in a message closes the connection, and the answer to the
/// message before it has been sent.
#[tokio::test]
async fn an_error_leaves_the_answer_before_it_sent() {
    let mut connection = mining_connection();
    let messages = vec![
        Sv2Message {
            channel_message: false,
            extension_type: EXTENSIONS_NEGOTIATION,
            message_type: REQUEST_EXTENSIONS,
            payload: extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION]),
        },
        Sv2Message {
            channel_message: false,
            extension_type: 0x7FFF,
            message_type: 0,
            payload: Vec::new(),
        },
    ];
    let (mut writer, mut client) = tokio::io::duplex(1_024);
    let (_shutdown_sender, mut shutdown) = watch::channel(());

    let answered = answer_in_turn(
        &mut connection,
        None,
        None,
        None,
        messages,
        None,
        &mut writer,
        &mut shutdown,
    )
    .await;

    assert_eq!(
        answered,
        Err("unsupported Stratum V2 extension 0x7fff".to_string())
    );
    drop(writer);
    let mut sent = Vec::new();
    client.read_to_end(&mut sent).await.unwrap();
    assert_eq!(sent[2], REQUEST_EXTENSIONS_ERROR);
}

/// `RequestExtensions` asking for `0x4D4D` and an unknown extension on a
/// Mining connection is answered with `0x4D4D` alone, and the connection's
/// channels then get the merge-mining disclosure.
#[tokio::test]
async fn a_mining_connection_is_granted_the_merge_mining_disclosure() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut connection = mining_connection();
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION, 0x0003]),
    };

    let frames = handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![request],
    )
    .await
    .unwrap();

    assert_eq!(
        frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_SUCCESS, 6, 0, 0][..],
                &extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION])[..],
            ]
            .concat()
        ]
    );
}

/// A connection that asks for no extension this node grants, here one with
/// no mining channels to disclose to, is answered with
/// `RequestExtensions.Error`: every extension it asked for unsupported, and
/// none required (0x0001).
#[tokio::test]
async fn an_unknown_extension_request_is_answered_with_an_error() {
    let mut connection = mining_connection();
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION]),
    };

    let frames = handle_messages(&mut connection, None, None, None, vec![request])
        .await
        .unwrap();

    assert_eq!(
        frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_ERROR, 8, 0, 0][..],
                &extensions_error_payload(9, &[MERGE_DISCLOSURE_EXTENSION])[..],
            ]
            .concat()
        ]
    );
}

/// A request that asks for no extension at all is answered with an empty
/// `RequestExtensions.Success`: nothing it asked for went unsupported.
#[tokio::test]
async fn an_empty_extension_request_is_answered_with_an_empty_success() {
    let mut connection = mining_connection();
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[]),
    };

    let frames = handle_messages(&mut connection, None, None, None, vec![request])
        .await
        .unwrap();

    assert_eq!(
        frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_SUCCESS, 4, 0, 0][..],
                &extensions_payload(9, &[])[..],
            ]
            .concat()
        ]
    );
}

/// A Mining connection asking for Worker-Specific Hashrate Tracking
/// (`0x0002`) and an unknown extension is granted `0x0002` alone.
#[tokio::test]
async fn a_mining_connection_is_granted_worker_tracking() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut connection = mining_connection();
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[WORKER_TRACKING_EXTENSION, 0x0003]),
    };

    let frames = handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![request],
    )
    .await
    .unwrap();

    assert_eq!(
        frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_SUCCESS, 6, 0, 0][..],
                &extensions_payload(9, &[WORKER_TRACKING_EXTENSION])[..],
            ]
            .concat()
        ]
    );
}

/// The extensions negotiation comes right after `SetupConnection.Success`,
/// before any other protocol message (0x0001). A Mining connection that asks
/// for `0x0002` after opening a channel is answered with
/// `RequestExtensions.Error`, and keeps mining without it.
#[tokio::test]
async fn worker_tracking_asked_for_after_a_channel_opened_is_not_granted() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let mut connection = mining_connection();
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    let open = Sv2Message {
        channel_message: false,
        extension_type: 0,
        message_type: MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        payload: binary_sv2::to_bytes(OpenExtendedMiningChannel {
            request_id: 1,
            user_identity: identity.as_str().try_into().unwrap(),
            nominal_hash_rate: 1.0,
            max_target: U256::new(&[0xff; 32]).unwrap(),
            min_extranonce_size: 8,
        })
        .unwrap(),
    };
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[WORKER_TRACKING_EXTENSION]),
    };

    let frames = handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![open, request],
    )
    .await
    .unwrap();

    assert_eq!(frames.len(), 2);
    assert_eq!(
        frames[0][2],
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS
    );
    assert_eq!(
        frames[1],
        [
            &[0x01, 0x00, REQUEST_EXTENSIONS_ERROR, 8, 0, 0][..],
            &extensions_error_payload(9, &[WORKER_TRACKING_EXTENSION])[..],
        ]
        .concat()
    );
}

/// Extensions are negotiated after `SetupConnection`; a request before it,
/// or a message of an extension that was not negotiated, closes the
/// connection.
#[tokio::test]
async fn extension_messages_before_setup_or_unknown_close_the_connection() {
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut fresh = Sv2Connection::new(registry);
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION]),
    };
    assert!(
        handle_messages(&mut fresh, None, None, None, vec![request])
            .await
            .is_err()
    );

    let mut connection = mining_connection();
    let unknown = Sv2Message {
        channel_message: false,
        extension_type: 0x0003,
        message_type: 0x00,
        payload: Vec::new(),
    };
    assert!(
        handle_messages(&mut connection, None, None, None, vec![unknown])
            .await
            .is_err()
    );
}

/// A Job Declaration connection asking for `0x5052` and `0x4C54` together,
/// as Knuth does, is granted both in one `RequestExtensions.Success`, in
/// Full-Template and in Coinbase-Only mode alike (CHIP-2026-12 Job
/// Declaration Mode Granting Rules 1 and 2: on Coinbase-Only, `0x4C54`
/// authorizes `0x0A` and chunked `0x5052` replies).
#[tokio::test]
async fn a_declarator_in_either_mode_is_granted_large_templates_beside_payout_outputs() {
    let (log, _capture) = TestLog::capture();
    for flags in [1, 0] {
        let granted = vec![PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION];
        let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
        let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
        let registry = Arc::new(Mutex::new(JobRegistry::new(
            PoolTransactionCache::new(),
            Some(MergeMiningCommitment::empty()),
        )));
        let mut connection = Sv2Connection::new(registry);
        let mut setup =
            binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, flags)).unwrap();
        connection
            .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
            .unwrap();
        let request = Sv2Message {
            channel_message: false,
            extension_type: EXTENSIONS_NEGOTIATION,
            message_type: REQUEST_EXTENSIONS,
            payload: extensions_payload(9, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION]),
        };

        let frames = handle_messages(
            &mut connection,
            Some(&mut channels),
            None,
            None,
            vec![request],
        )
        .await
        .unwrap();

        let payload = extensions_payload(9, &granted);
        assert_eq!(
            frames,
            vec![
                [
                    &[
                        0x01,
                        0x00,
                        REQUEST_EXTENSIONS_SUCCESS,
                        payload.len() as u8,
                        0,
                        0
                    ][..],
                    &payload[..],
                ]
                .concat()
            ]
        );
        assert!(connection.has_large_templates());
    }
    assert!(!log.text().contains("Refused"), "{}", log.text());
}

/// A Job Declaration connection on a Bitcoin Cash node that asks for
/// extensions without `0x4C54` gets `RequestExtensions.Error` requiring it,
/// grants nothing and is closed after the answer, with a warning that names
/// its address and what it asked for (CHIP-2026-12 Serving Bitcoin Cash).
#[tokio::test]
async fn a_request_without_large_templates_is_refused_with_a_warning_naming_the_peer() {
    let (log, _capture) = TestLog::capture();
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection =
        Sv2Connection::new(registry).with_peer("198.51.100.4:40000".parse().unwrap());
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 1)).unwrap();
    connection
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    let request = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[PAYOUT_OUTPUTS_EXTENSION]),
    };

    let frames = handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![request],
    )
    .await
    .unwrap();

    let payload = extensions_required_error_payload(9, &[], &[LARGE_TEMPLATES_EXTENSION]);
    assert_eq!(
        frames,
        vec![
            [
                &[
                    0x01,
                    0x00,
                    REQUEST_EXTENSIONS_ERROR,
                    payload.len() as u8,
                    0,
                    0
                ][..],
                &payload[..],
            ]
            .concat()
        ]
    );
    assert!(connection.is_closing());
    assert!(!connection.has_large_templates());
    let logged = log.text();
    assert!(logged.contains("WARN"), "{logged}");
    assert!(
        logged.contains(
            "Refused the Stratum V2 Full-Template Job Declaration connection from 198.51.100.4:40000: it requested 0x5052 without 0x4C54"
        ),
        "{logged}"
    );
}

/// A `0x4C54` message on a connection that did not negotiate it closes the
/// connection, as any unknown extension does.
#[tokio::test]
async fn a_large_templates_message_without_negotiation_closes_the_connection() {
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(registry);
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 1)).unwrap();
    connection
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    let page = Sv2Message {
        channel_message: false,
        extension_type: LARGE_TEMPLATES_EXTENSION,
        message_type: crate::stratum::sv2::large_templates::DECLARE_MINING_JOB_TRANSACTIONS,
        payload: vec![2, 0, 0, 0, 0, 0],
    };

    assert!(
        handle_messages(&mut connection, None, None, None, vec![page])
            .await
            .is_err()
    );
}

/// A Mining connection keeps getting `0x4D4D` alone, and a Bitcoin node's
/// Job Declaration connection, whose tokens carry no P2Pool terms, gets
/// neither: it is told `0x5052` is unsupported.
#[tokio::test]
async fn requested_payout_outputs_are_not_granted_to_mining_or_bitcoin_connections() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx.clone(), DEFAULT_VERSION_MASK);
    let mut mining = mining_connection();
    let both = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION, PAYOUT_OUTPUTS_EXTENSION]),
    };

    let mining_frames = handle_messages(&mut mining, Some(&mut channels), None, None, vec![both])
        .await
        .unwrap();

    assert_eq!(
        mining_frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_SUCCESS, 6, 0, 0][..],
                &extensions_payload(9, &[MERGE_DISCLOSURE_EXTENSION])[..],
            ]
            .concat()
        ]
    );
    assert!(!mining.has_payout_outputs());
    let mut bitcoin_channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let bitcoin_registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        None,
    )));
    let mut bitcoin = Sv2Connection::new(bitcoin_registry);
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
    bitcoin
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    let payout_outputs = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[PAYOUT_OUTPUTS_EXTENSION]),
    };

    let bitcoin_frames = handle_messages(
        &mut bitcoin,
        Some(&mut bitcoin_channels),
        None,
        None,
        vec![payout_outputs],
    )
    .await
    .unwrap();

    assert_eq!(
        bitcoin_frames,
        vec![
            [
                &[0x01, 0x00, REQUEST_EXTENSIONS_ERROR, 8, 0, 0][..],
                &extensions_error_payload(9, &[PAYOUT_OUTPUTS_EXTENSION])[..],
            ]
            .concat()
        ]
    );
}

/// A requested payout outputs message on a connection that did not
/// negotiate the extension closes it, as any unknown extension's does, and
/// so does a pool-to-client message of the extension sent by a client.
#[tokio::test]
async fn requested_payout_outputs_messages_outside_the_extension_close_the_connection() {
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(registry);
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
    connection
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    let request = Sv2Message {
        channel_message: false,
        extension_type: PAYOUT_OUTPUTS_EXTENSION,
        message_type: REQUEST_PAYOUT_OUTPUTS,
        payload: test_payout_outputs_request(1, &[1; 32], test_bch_prepared().template(), 1, &[]),
    };

    assert!(
        handle_messages(&mut connection, None, None, None, vec![request])
            .await
            .unwrap_err()
            .contains("unsupported Stratum V2 extension 0x5052")
    );

    assert!(connection.grant_payout_outputs());
    let stale = Sv2Message {
        channel_message: false,
        extension_type: PAYOUT_OUTPUTS_EXTENSION,
        message_type: PAYOUT_OUTPUTS_STALE,
        payload: Vec::new(),
    };
    assert!(
        handle_messages(&mut connection, None, None, None, vec![stale])
            .await
            .is_err()
    );
}

/// `user_identifier` is resolved by `MiningChannels::payout_identity`, the
/// same way an allocation is. A string that is not a payout address is
/// `invalid-request`, and the connection stays up.
#[tokio::test]
async fn an_unresolvable_verify_identity_is_invalid_request() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
    )));
    let mut connection = Sv2Connection::new(registry);
    let mut setup =
        binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
    connection
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    let negotiate = Sv2Message {
        channel_message: false,
        extension_type: EXTENSIONS_NEGOTIATION,
        message_type: REQUEST_EXTENSIONS,
        payload: extensions_payload(9, &[PAYOUT_OUTPUTS_EXTENSION, LARGE_TEMPLATES_EXTENSION]),
    };
    handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![negotiate],
    )
    .await
    .unwrap();
    assert!(connection.has_payout_outputs());
    let prepared = test_bch_prepared();
    let token = prepared
        .mining_job_token([0x11; 32], prepared.template().curtime)
        .unwrap();
    let verify = Sv2Message {
        channel_message: false,
        extension_type: PAYOUT_OUTPUTS_EXTENSION,
        message_type: VERIFY_PAYOUT_OUTPUTS,
        payload: test_verify_payout_outputs_request(
            4,
            &token,
            "not-an-address",
            prepared.template(),
            prepared.template().coinbasevalue,
            &[],
        ),
    };

    let frames = handle_messages(
        &mut connection,
        Some(&mut channels),
        None,
        None,
        vec![verify],
    )
    .await
    .unwrap();

    assert_eq!(frames[0][2], VERIFY_PAYOUT_OUTPUTS_ERROR);
    let mut payload = SerializedFrame::<Vec<u8>>::from_bytes(frames[0].clone())
        .unwrap()
        .payload()
        .to_vec();
    let error = RequestPayoutOutputsError::from_bytes(&mut payload).unwrap();
    assert_eq!(error.error_code.as_utf8_or_hex(), INVALID_REQUEST);
}

/// A Job Declaration connection that ends takes its tokens with it. A custom
/// job that then names one gets the ordinary `invalid-mining-job-token`
/// error, as a used token does, and the Mining connection stays up. The
/// token of a declarator that is still connected is found: with no channel
/// open, its job gets `invalid-channel-id`.
#[tokio::test]
async fn a_custom_job_on_a_token_of_a_closed_declarator_gets_an_error_reply() {
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let mut channels = MiningChannels::new(ctx, DEFAULT_VERSION_MASK);
    let prepared = test_bch_prepared();
    let cache = PoolTransactionCache::new();
    cache.set_prepared(Arc::clone(&prepared));
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        cache,
        Some(MergeMiningCommitment::empty()),
    )));
    let declarator_with_token = || {
        let mut declarator = Sv2Connection::new(Arc::clone(&registry));
        let mut setup =
            binary_sv2::to_bytes(test_sv2_setup(Protocol::JobDeclarationProtocol, 0)).unwrap();
        declarator
            .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
            .unwrap();
        assert!(declarator.grant_large_templates());
        declarator.negotiated();
        let allocated = declarator.on_allocate(1, "miner", None).unwrap();
        let mut payload = SerializedFrame::<Vec<u8>>::from_bytes(allocated[0].clone())
            .unwrap()
            .payload()
            .to_vec();
        let token = AllocateMiningJobTokenSuccess::from_bytes(&mut payload)
            .unwrap()
            .mining_job_token
            .as_bytes()
            .to_vec();
        (declarator, token)
    };
    let (closed, closed_token) = declarator_with_token();
    let (_connected, connected_token) = declarator_with_token();
    let mut mining = Sv2Connection::new(Arc::clone(&registry));
    let mut setup = binary_sv2::to_bytes(test_sv2_setup(Protocol::MiningProtocol, 2)).unwrap();
    mining
        .handle_message(MESSAGE_TYPE_SETUP_CONNECTION, &mut setup)
        .unwrap();
    assert!(mining.grant_large_templates());
    mining.negotiated();
    let custom_job = |token: Vec<u8>| Sv2Message {
        channel_message: false,
        extension_type: 0,
        message_type: MESSAGE_TYPE_SET_CUSTOM_MINING_JOB,
        payload: test_bch_custom_job(
            Arc::clone(&prepared),
            token,
            vec![],
            false,
            prepared.template().coinbasevalue,
        )
        .0,
    };

    drop(closed);
    let frames = handle_messages(
        &mut mining,
        Some(&mut channels),
        None,
        None,
        vec![custom_job(closed_token), custom_job(connected_token)],
    )
    .await
    .unwrap();

    let error_code = |frame: &Vec<u8>| {
        assert_eq!(frame[2], MESSAGE_TYPE_SET_CUSTOM_MINING_JOB_ERROR);
        let mut payload = SerializedFrame::<Vec<u8>>::from_bytes(frame.clone())
            .unwrap()
            .payload()
            .to_vec();
        SetCustomMiningJobError::from_bytes(&mut payload)
            .unwrap()
            .error_code
            .as_utf8_or_hex()
    };
    assert_eq!(frames.len(), 2);
    assert_eq!(error_code(&frames[0]), "invalid-mining-job-token");
    assert_eq!(error_code(&frames[1]), "invalid-channel-id");
}

#[tokio::test]
async fn bind_resolves_a_host_name() {
    let listener = bind("localhost", 0).await.unwrap();
    assert!(listener.first_local_addr().unwrap().ip().is_loopback());
}

/// A host name that resolves to both `::1` and `127.0.0.1` gets a listener
/// on each, on one port, so IPv6 and IPv4 miners both reach Stratum V2.
#[tokio::test]
async fn bind_serves_both_addresses_of_a_dual_stack_host_name() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    let port = crate::test_utils::free_dual_stack_port();
    let mut listener = bind("localhost", port).await.unwrap();
    assert_eq!(listener.port(), port);

    let ipv6_client = TcpStream::connect(SocketAddr::from((Ipv6Addr::LOCALHOST, port)))
        .await
        .unwrap();
    let (ipv6_server, ipv6_client_address) = listener.accept().await.unwrap();
    assert_eq!(
        ipv6_server.local_addr().unwrap().ip(),
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    );
    assert_eq!(ipv6_client_address, ipv6_client.local_addr().unwrap());

    let ipv4_client = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .unwrap();
    let (ipv4_server, ipv4_client_address) = listener.accept().await.unwrap();
    assert_eq!(
        ipv4_server.local_addr().unwrap().ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    assert_eq!(ipv4_client_address, ipv4_client.local_addr().unwrap());
}

#[tokio::test]
async fn bind_reports_an_unresolvable_host() {
    assert!(bind("no-such-host.invalid", 0).await.is_err());
}

#[tokio::test]
async fn noise_listener_answers_setup_connection_to_a_client_pinning_its_key() {
    let authority = test_sv2_authority();
    let listener = bind("localhost", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(8)),
        PoolTransactionCache::new(),
        None,
        None,
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));

    let mut client = TestSv2Client::connect(address, authority.public_key).await;
    client
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION,
            test_sv2_setup(Protocol::MiningProtocol, 0),
        )
        .await;
    client.receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS).await;

    shutdown_sender.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_client_pinning_another_authority_key_rejects_the_handshake() {
    let authority = test_sv2_authority();
    let listener = bind("localhost", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(8)),
        PoolTransactionCache::new(),
        None,
        None,
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));

    let mut stream = TcpStream::connect(address).await.unwrap();
    // The x-only key of secret 0x01..01: a valid key, but not the authority.
    let other_key = Keypair::from_seckey_slice(&Secp256k1::new(), &[1u8; 32])
        .unwrap()
        .x_only_public_key()
        .0
        .serialize();
    let initiator = Initiator::from_raw_k(other_key).unwrap();
    let (hello, waiting) = Handshake::initiator(initiator).step_0().unwrap();
    let mut encoder = NoiseEncoder::new();
    stream
        .write_all(encoder.encode_handshake(hello).as_ref())
        .await
        .unwrap();
    let mut reply = [0u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE];
    stream.read_exact(&mut reply).await.unwrap();
    assert!(waiting.step_2(reply).is_err());

    shutdown_sender.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn served_listener_answers_setup_connection() {
    let listener = bind("localhost", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(8)),
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
        None,
        None,
        None,
        true,
        shutdown_receiver,
    ));

    let mut stream = TcpStream::connect(address).await.unwrap();
    let setup = encode_message(
        SetupConnection {
            protocol: Protocol::JobDeclarationProtocol,
            min_version: 2,
            max_version: 2,
            flags: 0,
            endpoint_host: "localhost".try_into().unwrap(),
            endpoint_port: address.port(),
            vendor: "p2poolv2".try_into().unwrap(),
            hardware_version: "test".try_into().unwrap(),
            firmware: "test".try_into().unwrap(),
            device_id: "".try_into().unwrap(),
        },
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
    .unwrap();
    stream.write_all(&setup).await.unwrap();
    let mut response = vec![0u8; 64];
    let read = stream.read(&mut response).await.unwrap();
    response.truncate(read);
    let frame = SerializedFrame::<Vec<u8>>::from_bytes(response).unwrap();
    assert_eq!(
        frame.header().msg_type(),
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
    );

    shutdown_sender.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_connection_over_the_shared_limit_is_closed() {
    let listener = bind("localhost", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(0)),
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
        None,
        None,
        None,
        true,
        shutdown_receiver,
    ));

    let mut stream = TcpStream::connect(address).await.unwrap();
    let setup = encode_message(
        SetupConnection {
            protocol: Protocol::JobDeclarationProtocol,
            min_version: 2,
            max_version: 2,
            flags: 0,
            endpoint_host: "localhost".try_into().unwrap(),
            endpoint_port: address.port(),
            vendor: "p2poolv2".try_into().unwrap(),
            hardware_version: "test".try_into().unwrap(),
            firmware: "test".try_into().unwrap(),
            device_id: "".try_into().unwrap(),
        },
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
    .unwrap();
    let _ = stream.write_all(&setup).await;
    let mut response = vec![0u8; 64];
    let read = stream.read(&mut response).await.unwrap_or(0);
    assert_eq!(read, 0, "a connection without a permit gets no reply");

    shutdown_sender.send(()).unwrap();
    server.await.unwrap();
}

/// Over the wire, with Noise: one connection mines on an extended and a
/// standard channel while the coinbase grows from 1,900 direct P2PKH payouts,
/// which an extended job carries, to 2,000, whose suffix of about 68 KB it
/// cannot. The extended client hears `CloseChannel` with `coinbase-too-large`
/// instead of hashing its last job, the standard channel gets its header
/// job, and a new extended channel is refused with the same code while the
/// coinbase stays too large. Each step is printed as the record of the run.
#[tokio::test]
async fn an_extended_client_hears_why_its_channel_closes_when_the_coinbase_outgrows_its_jobs() {
    let fitting = test_bch_prepared_with_payee_count(1_900);
    let (template_sender, template_rx) = watch::channel(Some(Arc::clone(&fitting)));
    let (ctx, _emissions, _dirs) = test_bch_stratum_context("http://127.0.0.1:1").await;
    let authority = test_sv2_authority();
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(1)),
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));
    let mut client = TestSv2Client::connect(address, authority.public_key).await;
    client
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION,
            test_sv2_setup(Protocol::MiningProtocol, 0),
        )
        .await;
    client.receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS).await;
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    client
        .send_message(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0e12,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
        )
        .await;
    let mut open_payload = client
        .receive(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    let extended_channel = OpenExtendedMiningChannelSuccess::from_bytes(&mut open_payload)
        .unwrap()
        .channel_id;
    let mut job_payload = client.receive(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB).await;
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    println!(
        "1,900 payouts: extended channel {extended_channel} got job {} with a {}-byte coinbase suffix",
        job.job_id,
        job.coinbase_tx_suffix.as_bytes().len()
    );
    client
        .send_message(
            MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
            OpenStandardMiningChannel {
                request_id: 2,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0e12,
                max_target: U256::new(&[0xff; 32]).unwrap(),
            },
        )
        .await;
    client
        .receive(MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL_SUCCESS)
        .await;
    client.receive(MESSAGE_TYPE_NEW_MINING_JOB).await;

    let grown = test_bch_prepared_with_payee_count(2_000);
    let (_, grown_suffix_length) = grown.coinbase_part_lengths();
    template_sender.send(Some(grown)).unwrap();
    println!(
        "2,000 payouts: a {grown_suffix_length}-byte coinbase suffix; waiting up to 5 s for what \
         extended channel {extended_channel} hears"
    );
    let mut close_payload = client.receive(MESSAGE_TYPE_CLOSE_CHANNEL).await;
    let close = CloseChannel::from_bytes(&mut close_payload).unwrap();
    println!(
        "2,000 payouts: extended channel {} got CloseChannel, reason {}",
        close.channel_id,
        close.reason_code.as_utf8_or_hex()
    );
    let mut standard_payload = client.receive(MESSAGE_TYPE_NEW_MINING_JOB).await;
    let standard_job = NewMiningJob::from_bytes(&mut standard_payload).unwrap();
    println!(
        "2,000 payouts: standard channel {} got job {}",
        standard_job.channel_id, standard_job.job_id
    );
    client
        .send_message(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            OpenExtendedMiningChannel {
                request_id: 3,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0e12,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
        )
        .await;
    let mut refused_payload = client.receive(MESSAGE_TYPE_OPEN_MINING_CHANNEL_ERROR).await;
    let refused = OpenMiningChannelError::from_bytes(&mut refused_payload).unwrap();
    println!(
        "2,000 payouts: a new extended channel got OpenMiningChannel.Error {}",
        refused.error_code.as_utf8_or_hex()
    );

    assert!(grown_suffix_length > 65_535);
    assert_eq!(close.channel_id, extended_channel);
    assert_eq!(close.reason_code.as_utf8_or_hex(), "coinbase-too-large");
    assert_ne!(standard_job.channel_id, extended_channel);
    assert_eq!(refused.request_id, 3);
    assert_eq!(refused.error_code.as_utf8_or_hex(), "coinbase-too-large");

    shutdown_sender.send(()).unwrap();
    server.await.unwrap();
}

/// Share submissions, custom jobs and every Job Declaration message are
/// work, and so are the payout outputs and large templates extensions'
/// messages. Setting up, the extensions negotiation, opening, updating and
/// closing channels, and the other extensions' messages are not.
#[test]
fn only_work_messages_count_as_work() {
    use mining_sv2::{MESSAGE_TYPE_SUBMIT_SHARES_STANDARD, MESSAGE_TYPE_UPDATE_CHANNEL};
    for message_type in [
        MESSAGE_TYPE_SUBMIT_SHARES_STANDARD,
        MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
        MESSAGE_TYPE_SET_CUSTOM_MINING_JOB,
        MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
        MESSAGE_TYPE_DECLARE_MINING_JOB,
        MESSAGE_TYPE_PROVIDE_MISSING_TRANSACTIONS_SUCCESS,
        MESSAGE_TYPE_PUSH_SOLUTION,
    ] {
        assert!(is_work(0, message_type), "{message_type:#04x}");
    }
    for message_type in [
        MESSAGE_TYPE_SETUP_CONNECTION,
        MESSAGE_TYPE_OPEN_STANDARD_MINING_CHANNEL,
        MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
        MESSAGE_TYPE_UPDATE_CHANNEL,
        MESSAGE_TYPE_CLOSE_CHANNEL,
    ] {
        assert!(!is_work(0, message_type), "{message_type:#04x}");
    }
    assert!(is_work(PAYOUT_OUTPUTS_EXTENSION, REQUEST_PAYOUT_OUTPUTS));
    assert!(is_work(PAYOUT_OUTPUTS_EXTENSION, VERIFY_PAYOUT_OUTPUTS));
    assert!(is_work(LARGE_TEMPLATES_EXTENSION, 0x00));
    assert!(!is_work(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS));
    assert!(!is_work(MERGE_DISCLOSURE_EXTENSION, 0x00));
    assert!(!is_work(WORKER_TRACKING_EXTENSION, 0x00));
}

/// A plaintext Job Declaration connection of a node without merge mining,
/// served by `handle_connection`, its client, and the shared limit its
/// permit came from.
async fn idle_test_connection() -> (
    TcpStream,
    tokio::task::JoinHandle<()>,
    Arc<Semaphore>,
    watch::Sender<()>,
) {
    let mut listener = bind("127.0.0.1", 0).await.unwrap();
    let client = TcpStream::connect(listener.first_local_addr().unwrap())
        .await
        .unwrap();
    let (stream, peer) = listener.accept().await.unwrap();
    let permits = Arc::new(Semaphore::new(1));
    let permit = Arc::clone(&permits).acquire_owned().await.unwrap();
    // Without merge mining a token needs no template, so allocating one is
    // work the connection can do with nothing else set up.
    let registry = Arc::new(Mutex::new(JobRegistry::new(
        PoolTransactionCache::new(),
        None,
    )));
    let (shutdown_sender, shutdown) = watch::channel(());
    let connection = tokio::spawn(handle_connection(
        stream, peer, permit, registry, None, None, None, shutdown,
    ));
    // Let the connection start, so its idle deadline counts from now.
    tokio::task::yield_now().await;
    (client, connection, permits, shutdown_sender)
}

/// Send one message and return the type of the one frame answering it.
async fn exchange(client: &mut TcpStream, message: Vec<u8>) -> u8 {
    client.write_all(&message).await.unwrap();
    let mut response = vec![0u8; 512];
    let read = client.read(&mut response).await.unwrap();
    assert_ne!(read, 0, "the connection closed instead of answering");
    response.truncate(read);
    SerializedFrame::<Vec<u8>>::from_bytes(response)
        .unwrap()
        .header()
        .msg_type()
}

/// Whether the connection is still open, after letting it run.
async fn still_open(connection: &tokio::task::JoinHandle<()>, permits: &Semaphore) -> bool {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let open = !connection.is_finished();
    assert_eq!(permits.available_permits(), usize::from(!open));
    open
}

/// A connection that sends no work is closed `IDLE_TIMEOUT` after it
/// connected, and its permit freed: open one second before, closed at the
/// deadline. Setting up 600 s in does not move the deadline.
#[tokio::test(start_paused = true)]
async fn a_connection_without_work_is_closed_at_the_idle_timeout() {
    let (mut client, connection, permits, _shutdown) = idle_test_connection().await;
    tokio::time::advance(Duration::from_secs(600)).await;
    let setup = encode_message(
        test_sv2_setup(Protocol::JobDeclarationProtocol, 0),
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
    .unwrap();
    assert_eq!(
        exchange(&mut client, setup).await,
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
    );
    tokio::time::advance(IDLE_TIMEOUT - Duration::from_secs(601)).await;
    assert!(still_open(&connection, &permits).await);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(!still_open(&connection, &permits).await);
    connection.await.unwrap();
}

/// A work message keeps the connection open for another `IDLE_TIMEOUT`,
/// counted from the message: a token allocated 600 s in moves the deadline
/// to 600 s plus the timeout.
#[tokio::test(start_paused = true)]
async fn work_keeps_a_connection_open_for_another_idle_timeout() {
    let (mut client, connection, permits, _shutdown) = idle_test_connection().await;
    let setup = encode_message(
        test_sv2_setup(Protocol::JobDeclarationProtocol, 0),
        MESSAGE_TYPE_SETUP_CONNECTION,
    )
    .unwrap();
    assert_eq!(
        exchange(&mut client, setup).await,
        MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS
    );
    tokio::time::advance(Duration::from_secs(600)).await;
    let allocate = encode_message(
        AllocateMiningJobToken {
            request_id: 1,
            user_identifier: "miner".try_into().unwrap(),
        },
        MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN,
    )
    .unwrap();
    assert_eq!(
        exchange(&mut client, allocate).await,
        MESSAGE_TYPE_ALLOCATE_MINING_JOB_TOKEN_SUCCESS
    );
    tokio::time::advance(IDLE_TIMEOUT - Duration::from_secs(1)).await;
    assert!(still_open(&connection, &permits).await);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(!still_open(&connection, &permits).await);
    connection.await.unwrap();
}

/// A miner hands in a block in the moment of the stop. Its share is with the
/// node, and its answer with the miner, before serving ends. The `sim` feature
/// submits no blocks.
#[cfg(not(feature = "sim"))]
#[tokio::test]
async fn a_stop_waits_for_a_share_that_a_miner_has_handed_in() {
    let bitcoin_node = MockServer::start().await;
    let (submitted_tx, mut submitted) = mpsc::channel(1);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            submitted_tx.try_send(()).unwrap();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(serde_json::json!({"result": null, "error": null, "id": 1}))
        })
        .mount(&bitcoin_node)
        .await;
    let (ctx, mut emissions, _dirs) = test_bch_stratum_context(&bitcoin_node.uri()).await;
    let tracker = Arc::clone(&ctx.tracker_handle);
    let (_template_sender, template_rx) = watch::channel(Some(test_bch_prepared()));
    let authority = test_sv2_authority();
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::new(Semaphore::new(1)),
        PoolTransactionCache::new(),
        Some(MergeMiningCommitment::empty()),
        Some(Sv2Mining {
            ctx,
            version_mask: DEFAULT_VERSION_MASK,
            template_rx,
        }),
        Some(authority),
        None,
        true,
        shutdown_receiver,
    ));
    let mut miner = TestSv2Client::connect(address, authority.public_key).await;
    miner
        .send_message(
            MESSAGE_TYPE_SETUP_CONNECTION,
            test_sv2_setup(Protocol::MiningProtocol, 0),
        )
        .await;
    miner.receive(MESSAGE_TYPE_SETUP_CONNECTION_SUCCESS).await;
    let payout = bitcoin::Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        Network::Regtest,
    );
    let identity = encode_payout_address(&payout, BchShareNetwork::Regtest).unwrap();
    miner
        .send_message(
            MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL,
            OpenExtendedMiningChannel {
                request_id: 1,
                user_identity: identity.as_str().try_into().unwrap(),
                nominal_hash_rate: 1.0,
                max_target: U256::new(&[0xff; 32]).unwrap(),
                min_extranonce_size: 8,
            },
        )
        .await;
    let mut opened_payload = miner
        .receive(MESSAGE_TYPE_OPEN_EXTENDED_MINING_CHANNEL_SUCCESS)
        .await;
    let opened = OpenExtendedMiningChannelSuccess::from_bytes(&mut opened_payload).unwrap();
    let mut job_payload = miner.receive(MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB).await;
    let job = NewExtendedMiningJob::from_bytes(&mut job_payload).unwrap();
    let tracked = tracker.get_job(tracker.get_latest_job_id()).unwrap();
    let extranonce_prefix = hex::encode(opened.extranonce_prefix.as_bytes());
    let found = crate::test_utils::solve_job(&tracked, &extranonce_prefix, "0000000000000000");

    miner
        .send_message(
            MESSAGE_TYPE_SUBMIT_SHARES_EXTENDED,
            SubmitSharesExtended {
                channel_id: opened.channel_id,
                sequence_number: 1,
                job_id: job.job_id,
                nonce: found.header.nonce,
                ntime: found.header.time,
                version: job.version,
                extranonce: B032::new(&[0; 8]).unwrap(),
            },
        )
        .await;
    submitted.recv().await.unwrap();
    shutdown_sender.send(()).unwrap();
    timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(emissions.try_recv().unwrap().header, found.header);
    miner.receive(MESSAGE_TYPE_SUBMIT_SHARES_SUCCESS).await;
}

/// It has ten seconds to begin its handshake, and a stop does not wait for that.
#[tokio::test]
async fn a_stop_does_not_wait_for_a_client_that_says_nothing() {
    let listener = bind("127.0.0.1", 0).await.unwrap();
    let address = listener.first_local_addr().unwrap();
    let permits = Arc::new(Semaphore::new(1));
    let (shutdown_sender, shutdown_receiver) = watch::channel(());
    let server = tokio::spawn(serve(
        listener,
        Arc::clone(&permits),
        PoolTransactionCache::new(),
        None,
        None,
        Some(test_sv2_authority()),
        None,
        true,
        shutdown_receiver,
    ));
    let _silent = TcpStream::connect(address).await.unwrap();
    while permits.available_permits() == 1 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    shutdown_sender.send(()).unwrap();
    timeout(Duration::from_secs(1), server)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(permits.available_permits(), 1, "its connection has ended");
}

/// A client that reads gets its answer although the stop has come.
#[tokio::test]
async fn a_stop_does_not_wait_for_a_client_that_does_not_read() {
    let (mut writer, _unread) = tokio::io::duplex(4);
    let (shutdown_sender, mut shutdown) = watch::channel(());
    shutdown_sender.send(()).unwrap();

    assert!(write_frame(&mut writer, &[1; 4], &mut shutdown).await);
    let goes_on = timeout(
        Duration::from_secs(1),
        write_frame(&mut writer, &[2; 4], &mut shutdown),
    );
    assert!(!goes_on.await.unwrap());
}

/// A client that reads one millisecond before `WRITE_TIMEOUT` gets the whole
/// message, and its connection goes on.
#[tokio::test(start_paused = true)]
async fn a_client_that_reads_just_within_the_write_timeout_goes_on() {
    let (mut writer, mut client) = tokio::io::duplex(4);
    let (_shutdown_sender, mut shutdown) = watch::channel(());
    let reading = tokio::spawn(async move {
        tokio::time::sleep(WRITE_TIMEOUT - Duration::from_millis(1)).await;
        let mut taken = [0; 8];
        client.read_exact(&mut taken).await.unwrap();
        taken
    });

    assert!(write_frame(&mut writer, &[1; 8], &mut shutdown).await);
    assert_eq!(reading.await.unwrap(), [1; 8]);
}

/// A client that reads one millisecond after `WRITE_TIMEOUT` is too late.
#[tokio::test(start_paused = true)]
async fn a_client_that_reads_after_the_write_timeout_is_given_up() {
    let (mut writer, mut client) = tokio::io::duplex(4);
    let (_shutdown_sender, mut shutdown) = watch::channel(());
    let reading = tokio::spawn(async move {
        tokio::time::sleep(WRITE_TIMEOUT + Duration::from_millis(1)).await;
        let mut taken = [0; 8];
        client.read_exact(&mut taken).await
    });
    let began = Instant::now();

    assert!(!write_frame(&mut writer, &[1; 8], &mut shutdown).await);
    assert_eq!(began.elapsed(), WRITE_TIMEOUT);
    drop(writer);
    assert!(reading.await.unwrap().is_err(), "half of the message came");
}

/// A connection has five seconds to end.
#[tokio::test(start_paused = true)]
async fn a_stop_cuts_off_a_connection_that_does_not_end() {
    let (log, _guard) = TestLog::capture();
    let almost_late = CONNECTIONS_END_WAIT - Duration::from_millis(1);
    let mut slow = JoinSet::new();
    slow.spawn(tokio::time::sleep(almost_late));
    let began = Instant::now();

    let_connections_end(slow).await;

    assert_eq!(began.elapsed(), almost_late);
    assert_eq!(log.text(), "");

    let held = Arc::new(());
    let holds = Arc::clone(&held);
    let mut stuck = JoinSet::new();
    stuck.spawn(async move {
        let _holds = holds;
        future::pending().await
    });
    let began = Instant::now();

    let_connections_end(stuck).await;
    tokio::task::yield_now().await;

    assert_eq!(began.elapsed(), CONNECTIONS_END_WAIT);
    assert!(log.text().contains("within 5s, cutting off 1"));
    assert_eq!(Arc::strong_count(&held), 1, "its work has ended");
}
