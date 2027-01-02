// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

// Imports for setup_test_chain_store_handle (available with test-utils feature)
#[cfg(any(test, feature = "test-utils"))]
use crate::config::BitcoinCashNetwork;
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::chain::chain_store_handle::ChainStoreHandle;
#[cfg(any(test, feature = "test-utils"))]
use crate::store::Store;
#[cfg(any(test, feature = "test-utils"))]
use crate::store::writer::{StoreHandle, StoreWriter, write_channel};
#[cfg(test)]
use crate::stratum::sv2::LongerJobsBudget;
use p2poolv2_wallet::payout_address::PayoutAddress;
#[cfg(any(test, feature = "test-utils"))]
use std::net::Ipv6Addr;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::Arc;
#[cfg(any(test, feature = "test-utils"))]
use std::sync::Mutex;
#[cfg(any(test, feature = "test-utils"))]
use tempfile::{TempDir, tempdir};
#[cfg(any(test, feature = "test-utils"))]
use tracing::subscriber::DefaultGuard;

// Imports for TestShareBlockBuilder and related helpers (available with test-utils feature)
#[cfg(any(test, feature = "test-utils"))]
use crate::pool_difficulty::PoolDifficulty;
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::bch_headers::KnownBchHeader;
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::coinbase_proof::CoinbaseProof;
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::share_block::{
    ShareBlock, ShareHeader, ShareTransaction, empty_bitcoin_coinbase,
};
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::share_version::{MAX_SUPPORTED_SHARE_VERSION, ShareVersion};
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::transactions::coinbase::build_sharechain_coinbase_transaction;
#[cfg(any(test, feature = "test-utils"))]
use bitcoin::hashes::Hash;
#[cfg(any(test, feature = "test-utils"))]
use bitcoin::hashes::sha256d;
#[cfg(any(test, feature = "test-utils"))]
use bitcoin::{
    Address, Block, BlockHash, CompactTarget, CompressedPublicKey, Transaction, block::Header,
};
#[cfg(any(test, feature = "test-utils"))]
use p2poolv2_wallet::share_owner::ShareOwner;
#[cfg(any(test, feature = "test-utils"))]
use std::str::FromStr;

// Imports only needed for internal tests
#[cfg(any(test, feature = "test-utils"))]
use crate::accounting::OutputPair;
#[cfg(any(test, feature = "test-utils"))]
use crate::accounting::payout::coinbase_budget::PayoutSplit;
#[cfg(any(test, feature = "test-utils"))]
use crate::accounting::payout::payout_distribution::build_pplns_outputs;
#[cfg(any(test, feature = "test-utils"))]
use crate::accounting::payout::payout_levels::{MIN_PAYOUT_LEVEL, PplnsWeights};
#[cfg(test)]
use crate::accounting::stats::metrics;
#[cfg(any(test, feature = "test-utils"))]
use crate::address::Address as P2PoolAddress;
#[cfg(test)]
use crate::config::{Chain, PoolMode};
#[cfg(test)]
use crate::config::{StratumConfig, Sv2Authority};
#[cfg(test)]
use crate::pool_difficulty::AsertParent;
#[cfg(test)]
use crate::pool_difficulty::MockPoolDifficulty;
#[cfg(test)]
use crate::shares::auxpow::{AuxProof, AuxiliaryTree, Disclosure, TokenLeaf};
#[cfg(test)]
use crate::shares::bch_asert::{BchAsert, TickInfo};
#[cfg(test)]
use crate::shares::bch_coinbase::BchCoinbase;
#[cfg(test)]
use crate::shares::bch_message_spend::{LineChain, MessageAction, ShareCoin, UnsignedMessageSpend};
#[cfg(test)]
use crate::shares::bch_trade::TradeKey;
#[cfg(test)]
use crate::shares::chain::chain_store_handle::MockChainStoreHandle;
#[cfg(any(test, feature = "test-utils"))]
use crate::shares::coinbase_limit::CoinbaseLimit;
#[cfg(test)]
use crate::shares::merge_mining::MergeMiningCommitment;
use crate::shares::share_commitment::ShareCommitment;
use crate::shares::transactions::coinbase::compute_witness_root;
#[cfg(test)]
use crate::shares::witness_commitment::WitnessCommitment;
#[cfg(test)]
use crate::sim_overrides;
#[cfg(any(test, feature = "test-utils"))]
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum;
#[cfg(test)]
use crate::stratum::block_submit::FoundBlockSubmitter;
#[cfg(test)]
use crate::stratum::emission::EmissionReceiver;
#[cfg(test)]
use crate::stratum::merge_disclosure::{
    EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS, REQUEST_EXTENSIONS_SUCCESS, extensions_payload,
    requested_extensions,
};
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::messages::Notify;
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::messages::Response;
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::messages::SimpleRequest;
#[cfg(test)]
use crate::stratum::server::StratumContext;
#[cfg(test)]
use crate::stratum::session::{EXTRANONCE1_SIZE, EXTRANONCE2_SIZE};
#[cfg(test)]
use crate::stratum::sv2::large_templates::RequestTransactionDataTransactionsOwned;
#[cfg(test)]
use crate::stratum::sv2::payout_outputs::{
    RequestPayoutOutputs, RequestPayoutOutputsSuccess, VerifyPayoutOutputs,
};
#[cfg(test)]
use crate::stratum::sv2::{Declaration, DeclaredJob, encode_extension_frame, encode_message};
#[cfg(test)]
use crate::stratum::sv2::{NoiseTransport, Sv2Message, decode_plain_frames};
#[cfg(any(test, feature = "test-utils"))]
use crate::stratum::work::block_template::BlockTemplate;
#[cfg(test)]
use crate::stratum::work::block_template::TemplateTransaction;
#[cfg(any(test, feature = "test-utils"))]
use crate::stratum::work::coinbase::build_bitcoin_coinbase_transaction;
#[cfg(test)]
use crate::stratum::work::coinbase::{EXTRANONCE_SEPARATOR, build_declared_coinbase};
#[cfg(any(test, feature = "test-utils"))]
use crate::stratum::work::coinbase_tag::ShareChainId;
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::work::difficulty::validate::validate_bitcoin_difficulty;
#[cfg(test)]
use crate::stratum::work::gbt::build_merkle_branches_for_template;
#[cfg(test)]
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
#[cfg(test)]
use crate::stratum::work::merge_tokens::MinerTokenJob;
#[cfg(any(test, feature = "test-utils"))]
use crate::stratum::work::merge_tokens::{MergeMinedToken, TokenSet};
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::work::prepared_notify::build_notify_from_prepared;
#[cfg(any(test, feature = "test-utils"))]
use crate::stratum::work::prepared_notify::{PreparedNotifyParams, PreparedNotifyParamsBuilder};
#[cfg(test)]
use crate::stratum::work::tracker::JobDetails;
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::work::tracker::JobId;
#[cfg(all(test, feature = "stratum-v1"))]
use crate::stratum::work::tracker::JobTracker;
#[cfg(test)]
use crate::stratum::work::tracker::start_tracker_actor;
#[cfg(test)]
use binary_sv2::{B064K, B0255, Deserialize, GetSize, Seq0255, Serialize, Str0255, U256};
#[cfg(test)]
use bitcoin::Target;
#[cfg(any(test, feature = "test-utils"))]
use bitcoin::TxMerkleNode;
#[cfg(test)]
use bitcoin::consensus::{deserialize, serialize};
#[cfg(test)]
use bitcoin::script::Builder;
#[cfg(any(test, feature = "test-utils"))]
use bitcoin::script::PushBytesBuf;
use bitcoin::secp256k1::Secp256k1;
#[cfg(test)]
use bitcoin::{Amount, NetworkKind, PrivateKey};
#[cfg(test)]
use bitcoindrpc::BitcoindRpcClient;
#[cfg(test)]
use codec_sv2::{
    Decoder, Decrypted, Handshake, NoiseDecoder, NoiseEncoder, TransportDecryptState,
    TransportEncryptState,
};
#[cfg(test)]
use common_messages_sv2::{Protocol, SetupConnection};
#[cfg(test)]
use framing_sv2::framing::SerializedFrame;
#[cfg(test)]
use mining_sv2::{
    MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH, MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB,
    MESSAGE_TYPE_NEW_MINING_JOB, MESSAGE_TYPE_SET_TARGET, SetCustomMiningJob,
};
#[cfg(test)]
use noise_sv2::{INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE, Initiator};
#[cfg(all(test, feature = "stratum-v1"))]
use p2poolv2_config::DEFAULT_VERSION_MASK;
#[cfg(test)]
use p2poolv2_wallet::bch_share::BchShareNetwork;
#[cfg(test)]
use rand::{RngExt, rng};
#[cfg(any(test, feature = "test-utils"))]
use std::collections::HashMap;
#[cfg(test)]
use std::collections::VecDeque;
#[cfg(any(test, feature = "test-utils"))]
use std::net::SocketAddr;
#[cfg(any(test, feature = "test-utils"))]
use std::time::Duration;
#[cfg(test)]
use template_distribution_sv2::{
    NewTemplateOwned, RequestTransactionDataSuccessOwned, SetNewPrevHashOwned,
};
#[cfg(any(test, feature = "test-utils"))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(any(test, feature = "test-utils"))]
use tokio::net::TcpListener;
#[cfg(any(test, feature = "test-utils"))]
use tokio::net::TcpStream;
#[cfg(any(test, feature = "test-utils"))]
use tokio::sync::mpsc;
#[cfg(any(test, feature = "test-utils"))]
use tokio::time::timeout;

/// Reference-codec client for tests of the authenticated SV2 wire exchange.
#[cfg(test)]
pub(crate) struct TestSv2Client {
    stream: TcpStream,
    encoder: NoiseEncoder,
    decoder: NoiseDecoder,
    encrypt: TransportEncryptState,
    decrypt: Option<TransportDecryptState>,
}

#[cfg(test)]
impl TestSv2Client {
    /// Encode a typed message with the protocol's channel bit before sending.
    pub(crate) async fn send_message<T: Serialize + GetSize>(
        &mut self,
        message_type: u8,
        message: T,
    ) {
        self.send(encode_message(message, message_type).unwrap())
            .await;
    }

    /// Connect and authenticate the server against its configured authority.
    pub(crate) async fn connect(address: SocketAddr, authority_public_key: [u8; 32]) -> Self {
        timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let initiator = Initiator::from_raw_k(authority_public_key).unwrap();
            let (hello, waiting) = Handshake::initiator(initiator).step_0().unwrap();
            let mut encoder = NoiseEncoder::new();
            stream
                .write_all(encoder.encode_handshake(hello).as_ref())
                .await
                .unwrap();
            let mut reply = [0u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE];
            stream.read_exact(&mut reply).await.unwrap();
            let (encrypt, decrypt) = waiting.step_2(reply).unwrap().split();
            Self {
                stream,
                encoder,
                decoder: NoiseDecoder::new(),
                encrypt,
                decrypt: Some(decrypt),
            }
        })
        .await
        .expect("SV2 handshake timed out")
    }

    /// Ask for `extensions` right after `SetupConnection.Success`, as a Job
    /// Declaration or work-selection Mining client of a Bitcoin Cash node
    /// must for `0x4C54`, and check that every one is granted, in the order
    /// the node lists its grants.
    pub(crate) async fn negotiate_extensions(&mut self, request_id: u16, extensions: &[u16]) {
        self.send(
            encode_extension_frame(
                EXTENSIONS_NEGOTIATION,
                REQUEST_EXTENSIONS,
                false,
                &extensions_payload(request_id, extensions),
            )
            .unwrap(),
        )
        .await;
        assert_eq!(
            self.receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS_SUCCESS)
                .await,
            extensions_payload(request_id, extensions)
        );
    }

    /// Send a frame with a separate first-byte write.
    pub(crate) async fn send(&mut self, frame: Vec<u8>) {
        timeout(Duration::from_secs(5), async {
            let frame = SerializedFrame::<Vec<u8>>::from_bytes(frame).unwrap();
            let wire: Vec<u8> = self
                .encoder
                .encode_transport(frame, &mut self.encrypt)
                .unwrap();
            self.stream.write_all(&wire[..1]).await.unwrap();
            tokio::task::yield_now().await;
            self.stream.write_all(&wire[1..]).await.unwrap();
        })
        .await
        .expect("SV2 write timed out");
    }

    /// Send adjacent encrypted frames in one socket write.
    pub(crate) async fn send_pair(&mut self, first: Vec<u8>, second: Vec<u8>) {
        timeout(Duration::from_secs(5), async {
            let first = SerializedFrame::<Vec<u8>>::from_bytes(first).unwrap();
            let second = SerializedFrame::<Vec<u8>>::from_bytes(second).unwrap();
            let mut wire: Vec<u8> = self
                .encoder
                .encode_transport(first, &mut self.encrypt)
                .unwrap();
            let next: Vec<u8> = self
                .encoder
                .encode_transport(second, &mut self.encrypt)
                .unwrap();
            wire.extend_from_slice(&next);
            self.stream.write_all(&wire).await.unwrap();
        })
        .await
        .expect("SV2 write timed out");
    }

    /// Read the expected message, allowing unsolicited mining job notifications.
    pub(crate) async fn receive(&mut self, expected_type: u8) -> Vec<u8> {
        self.receive_extension(0, expected_type).await
    }

    /// Read the expected message of `extension_type`, 0 for the base
    /// protocol, allowing unsolicited mining job notifications.
    pub(crate) async fn receive_extension(
        &mut self,
        extension_type: u16,
        expected_type: u8,
    ) -> Vec<u8> {
        self.receive_extension_within(Duration::from_secs(5), extension_type, expected_type)
            .await
    }

    /// `receive_extension`, waiting up to `wait` for a message a peer sends
    /// on its own, such as a push after the next share.
    pub(crate) async fn receive_extension_within(
        &mut self,
        wait: Duration,
        extension_type: u16,
        expected_type: u8,
    ) -> Vec<u8> {
        timeout(wait, async {
            loop {
                let window = self.decoder.read_buf();
                let filled = window.len();
                self.stream.read_exact(window).await.unwrap();
                self.decoder.advance(filled).unwrap();
                let state = self.decrypt.take().unwrap();
                match self.decoder.next_transport_frame(state).unwrap() {
                    Decrypted::Frame(mut frame, state) => {
                        self.decrypt = Some(state);
                        let header = frame.header();
                        if header.ext_type_without_channel_msg() == extension_type
                            && header.msg_type() == expected_type
                        {
                            return frame.payload().to_vec();
                        }
                        assert!(
                            header.ext_type_without_channel_msg() == 0
                                && matches!(
                                    header.msg_type(),
                                    MESSAGE_TYPE_MINING_SET_NEW_PREV_HASH
                                        | MESSAGE_TYPE_NEW_EXTENDED_MINING_JOB
                                        | MESSAGE_TYPE_NEW_MINING_JOB
                                        | MESSAGE_TYPE_SET_TARGET
                                ),
                            "unexpected SV2 message {:#06x}/{} while waiting for \
                             {extension_type:#06x}/{expected_type}",
                            header.ext_type_without_channel_msg(),
                            header.msg_type()
                        );
                    }
                    Decrypted::Incomplete(state) => self.decrypt = Some(state),
                }
            }
        })
        .await
        .expect("SV2 response timed out")
    }
}

/// Server side of one Stratum V2 test connection, unencrypted or over Noise:
/// a stand-in Template Provider, for example.
#[cfg(test)]
pub(crate) struct TestSv2Server {
    stream: TcpStream,
    noise: Option<NoiseTransport>,
    decoder: Decoder,
    inbox: Vec<u8>,
    received: VecDeque<Sv2Message>,
}

#[cfg(test)]
impl TestSv2Server {
    /// Accept the next connection on `listener`. With `authority`, answer
    /// its Noise handshake signed by that key first.
    pub(crate) async fn accept(listener: &TcpListener, authority: Option<&Sv2Authority>) -> Self {
        timeout(Duration::from_secs(5), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let noise = match authority {
                Some(authority) => Some(
                    NoiseTransport::accept(&mut stream, authority)
                        .await
                        .unwrap(),
                ),
                None => None,
            };
            Self {
                stream,
                noise,
                decoder: Decoder::new(),
                inbox: Vec::new(),
                received: VecDeque::new(),
            }
        })
        .await
        .expect("SV2 test client did not connect")
    }

    /// Send one typed message.
    pub(crate) async fn send_message<T: Serialize + GetSize>(
        &mut self,
        message_type: u8,
        message: T,
    ) {
        self.send_frame(encode_message(message, message_type).unwrap())
            .await;
    }

    /// Send one unencrypted frame, such as an extension's message.
    pub(crate) async fn send_frame(&mut self, frame: Vec<u8>) {
        let wire = match self.noise.as_mut() {
            Some(noise) => noise.encrypt(frame).unwrap(),
            None => frame,
        };
        timeout(Duration::from_secs(5), self.stream.write_all(&wire))
            .await
            .expect("SV2 test write timed out")
            .unwrap();
    }

    /// Answer the client's `RequestExtensions`, which must be its next
    /// message, with a `RequestExtensions.Success` that grants `granted`.
    /// Returns the extensions the client asked for.
    pub(crate) async fn answer_extensions(&mut self, granted: &[u16]) -> Vec<u16> {
        let request = self
            .receive_extension(EXTENSIONS_NEGOTIATION, REQUEST_EXTENSIONS)
            .await;
        let (request_id, asked) =
            requested_extensions(&request).expect("malformed RequestExtensions");
        self.send_frame(
            encode_extension_frame(
                EXTENSIONS_NEGOTIATION,
                REQUEST_EXTENSIONS_SUCCESS,
                false,
                &extensions_payload(request_id, granted),
            )
            .unwrap(),
        )
        .await;
        asked
    }

    /// The payload of the client's next message, which must be of
    /// `expected_type`.
    pub(crate) async fn receive(&mut self, expected_type: u8) -> Vec<u8> {
        self.receive_extension(0, expected_type).await
    }

    /// The payload of the client's next message, which must be extension
    /// `extension_type`'s (0 for the base protocol) `expected_type`.
    pub(crate) async fn receive_extension(
        &mut self,
        extension_type: u16,
        expected_type: u8,
    ) -> Vec<u8> {
        timeout(Duration::from_secs(5), async {
            let mut buffer = vec![0u8; 64 * 1024];
            while self.received.is_empty() {
                let count = self.stream.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0, "SV2 test client closed the connection");
                let messages = match self.noise.as_mut() {
                    Some(noise) => noise.decode(&buffer[..count]).unwrap(),
                    None => {
                        decode_plain_frames(&mut self.decoder, &mut self.inbox, &buffer[..count])
                            .unwrap()
                    }
                };
                self.received.extend(messages);
            }
            let message = self.received.pop_front().unwrap();
            assert_eq!(
                message.extension_type, extension_type,
                "unexpected SV2 extension"
            );
            assert_eq!(
                message.message_type, expected_type,
                "unexpected SV2 message type"
            );
            message.payload
        })
        .await
        .expect("SV2 test message timed out")
    }
}

/// What a client asked a [`TestSocksProxy`] to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocksRequest {
    /// The request's address type: 1 an IPv4 address, 3 a name, 4 an IPv6
    /// address.
    pub address_type: u8,
    /// The name, or the address's bytes.
    pub host: Vec<u8>,
    pub port: u16,
    /// The username the client sent, when the proxy asked for one.
    pub username: Option<Vec<u8>>,
}

/// A SOCKS5 proxy for tests: a stand-in for Tor's SOCKS port, or an I2P
/// router's. Whatever a `CONNECT` names, the proxy relays the connection to
/// its `upstream`, as Tor carries an onion name to the service behind it;
/// without an upstream it answers "connection refused".
pub struct TestSocksProxy {
    /// `HOST:PORT` the proxy listens on.
    pub address: String,
    requests: mpsc::UnboundedReceiver<SocksRequest>,
}

impl TestSocksProxy {
    /// Start the proxy. With `ask_username` it picks username/password
    /// authentication, as Tor does when a client offers it.
    pub async fn start(upstream: Option<SocketAddr>, ask_username: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (requests_tx, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let requests_tx = requests_tx.clone();
                tokio::spawn(Self::serve(client, upstream, ask_username, requests_tx));
            }
        });
        Self { address, requests }
    }

    /// The next `CONNECT` a client sent.
    pub async fn next_request(&mut self) -> SocksRequest {
        timeout(Duration::from_secs(5), self.requests.recv())
            .await
            .expect("no SOCKS5 request reached the test proxy")
            .expect("the test proxy stopped")
    }

    async fn serve(
        mut client: TcpStream,
        upstream: Option<SocketAddr>,
        ask_username: bool,
        requests: mpsc::UnboundedSender<SocksRequest>,
    ) {
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        let mut methods = vec![0u8; usize::from(greeting[1])];
        client.read_exact(&mut methods).await.unwrap();
        let username = if ask_username {
            assert!(methods.contains(&2), "the client offered no username");
            client.write_all(&[5, 2]).await.unwrap();
            let mut header = [0u8; 2];
            client.read_exact(&mut header).await.unwrap();
            let mut username = vec![0u8; usize::from(header[1])];
            client.read_exact(&mut username).await.unwrap();
            let mut length = [0u8; 1];
            client.read_exact(&mut length).await.unwrap();
            let mut password = vec![0u8; usize::from(length[0])];
            client.read_exact(&mut password).await.unwrap();
            client.write_all(&[1, 0]).await.unwrap();
            Some(username)
        } else {
            client.write_all(&[5, 0]).await.unwrap();
            None
        };
        let mut request = [0u8; 4];
        client.read_exact(&mut request).await.unwrap();
        let address_type = request[3];
        let length = match address_type {
            1 => 4,
            4 => 16,
            _ => {
                let mut length = [0u8; 1];
                client.read_exact(&mut length).await.unwrap();
                usize::from(length[0])
            }
        };
        let mut host = vec![0u8; length];
        client.read_exact(&mut host).await.unwrap();
        let mut port = [0u8; 2];
        client.read_exact(&mut port).await.unwrap();
        let _ = requests.send(SocksRequest {
            address_type,
            host,
            port: u16::from_be_bytes(port),
            username,
        });
        let Some(upstream) = upstream else {
            // Reply 5: connection refused.
            let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return;
        };
        let mut upstream = TcpStream::connect(upstream).await.unwrap();
        client
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    }
}

/// The `NewTemplate` a Bitcoin Cash Template Provider sends for a BCHN
/// `template`: the specification's height push as the coinbase prefix, no
/// required coinbase outputs, and its transactions' merkle path.
#[cfg(test)]
pub(crate) fn test_tdp_new_template(
    template_id: u64,
    future: bool,
    template: &BlockTemplate,
) -> NewTemplateOwned {
    let prefix = Builder::new()
        .push_int(i64::from(template.height))
        .into_script()
        .into_bytes();
    let merkle_path = build_merkle_branches_for_template(template)
        .unwrap()
        .into_iter()
        .map(|branch| branch.to_byte_array().into())
        .collect::<Vec<_>>();
    NewTemplateOwned {
        template_id,
        future_template: future,
        version: template.version as u32,
        coinbase_tx_version: 2,
        coinbase_prefix: prefix.try_into().unwrap(),
        coinbase_tx_input_sequence: u32::MAX,
        coinbase_tx_value_remaining: template.coinbasevalue,
        coinbase_tx_outputs_count: 0,
        coinbase_tx_outputs: Vec::new().try_into().unwrap(),
        coinbase_tx_locktime: 0,
        merkle_path: merkle_path.try_into().unwrap(),
    }
}

/// The `SetNewPrevHash` that activates `template_id` for a BCHN `template`.
#[cfg(test)]
pub(crate) fn test_tdp_set_new_prev_hash(
    template_id: u64,
    template: &BlockTemplate,
) -> SetNewPrevHashOwned {
    let prev_hash = BlockHash::from_str(&template.previousblockhash).unwrap();
    let bits = CompactTarget::from_unprefixed_hex(&template.bits).unwrap();
    SetNewPrevHashOwned {
        template_id,
        prev_hash: prev_hash.to_byte_array().into(),
        ntime_start: template.curtime,
        n_bits: bits.to_consensus(),
        target: bitcoin::Target::from_compact(bits).to_le_bytes().into(),
    }
}

/// `RequestTransactionData.Success` with a BCHN `template`'s transactions.
#[cfg(test)]
pub(crate) fn test_tdp_transaction_data(
    template_id: u64,
    template: &BlockTemplate,
) -> RequestTransactionDataSuccessOwned {
    let transactions = template
        .transactions
        .iter()
        .map(|transaction| hex::decode(&transaction.data).unwrap().try_into().unwrap())
        .collect::<Vec<_>>();
    RequestTransactionDataSuccessOwned {
        template_id,
        excess_data: Vec::new().try_into().unwrap(),
        transaction_list: transactions.try_into().unwrap(),
    }
}

/// A large templates page (`RequestTransactionData.Transactions`) of
/// `transactions` for `template_id`.
#[cfg(test)]
pub(crate) fn test_tdp_transactions_page(
    template_id: u64,
    transactions: &[bitcoin::Transaction],
) -> RequestTransactionDataTransactionsOwned {
    let transactions = transactions
        .iter()
        .map(|transaction| serialize(transaction).try_into().unwrap())
        .collect::<Vec<_>>();
    RequestTransactionDataTransactionsOwned {
        template_id,
        transaction_list: transactions.try_into().unwrap(),
    }
}

/// `template` with `transactions`, in the order given, in place of its own:
/// the template a provider builds when its mempool changes.
#[cfg(test)]
pub(crate) fn test_template_with_transactions(
    template: &BlockTemplate,
    transactions: &[bitcoin::Transaction],
) -> BlockTemplate {
    let mut changed = template.clone();
    changed.transactions = transactions
        .iter()
        .map(|transaction| {
            let txid = transaction.compute_txid().to_string();
            TemplateTransaction {
                data: hex::encode(serialize(transaction)),
                txid: txid.clone(),
                hash: txid,
                depends: Vec::new(),
                fee: 0,
                sigops: 0,
                weight: 0,
            }
        })
        .collect();
    changed
}

/// Well-known secp256k1 compressed public keys (multiples of the generator G).
/// Use these when constructing test share blocks that need distinct, valid miner keys.
#[cfg(any(test, feature = "test-utils"))]
pub const PUBKEY_G: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
#[cfg(any(test, feature = "test-utils"))]
pub const PUBKEY_2G: &str = "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5";
#[cfg(any(test, feature = "test-utils"))]
pub const PUBKEY_3G: &str = "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9";
#[cfg(any(test, feature = "test-utils"))]
pub const PUBKEY_4G: &str = "02e493dbf1c10d80f3581e4904930b1404cc6c13900ee0758474fa94abe8c4cd13";
#[cfg(any(test, feature = "test-utils"))]
pub const PUBKEY_5G: &str = "022f8bde4d1a07209355b4a7250a5c5128e88b84bddc619ab7cba8d569b240efe4";

#[cfg(any(test, feature = "test-utils"))]
pub fn make_test_address(index: usize) -> PayoutAddress {
    let pubkey_hex = match index {
        1 => PUBKEY_G,
        2 => PUBKEY_2G,
        3 => PUBKEY_3G,
        4 => PUBKEY_4G,
        _ => panic!("index must be 1-4"),
    };
    let pubkey: bitcoin::CompressedPublicKey = pubkey_hex.parse().unwrap();
    Address::p2wpkh(&pubkey, bitcoin::Network::Regtest).into()
}

/// Share chain address for a well known test pubkey, via the BIP086 tweak.
///
/// The value differs from `make_test_address` for the same index because the
/// taproot output key is not just the pubkey hash, so tests cannot accidentally
/// pass one where the other belongs.
#[cfg(any(test, feature = "test-utils"))]
pub fn make_test_share_address(index: usize, network: bitcoin::Network) -> P2PoolAddress {
    let pubkey_hex = match index {
        1 => PUBKEY_G,
        2 => PUBKEY_2G,
        3 => PUBKEY_3G,
        4 => PUBKEY_4G,
        5 => PUBKEY_5G,
        _ => panic!("index must be 1-5"),
    };
    let pubkey: bitcoin::CompressedPublicKey = pubkey_hex.parse().unwrap();
    let secp = Secp256k1::verification_only();
    P2PoolAddress::from_internal_key(pubkey.0.x_only_public_key().0, None, network, &secp).unwrap()
}

/// The witness program of a well known test share chain address.
///
/// Takes no network, and that is the point: the program is what a
/// `ShareHeader` stores, and it is identical on every network. Anything that
/// needs the bech32m spelling wants [`make_test_share_address`] instead.
#[cfg(any(test, feature = "test-utils"))]
pub fn make_test_share_program(index: usize) -> bitcoin::WitnessProgram {
    make_test_share_address(index, bitcoin::Network::Signet).witness_program()
}

/// A share coinbase for a well known test miner.
///
/// The weak block hash is derived from `index` so that two miners get two
/// distinct coinbases, and so that this helper keeps the property the real
/// coinbase has: its txid is a function of the share, not of the miner alone.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_coinbase_transaction(index: usize) -> bitcoin::Transaction {
    build_sharechain_coinbase_transaction(
        &ShareOwner::Taproot(make_test_share_program(index)),
        BlockHash::from_byte_array([index as u8; 32]),
        &[],
    )
}

/// Return a port that is free on both IPv4 and IPv6 for every address.
///
/// Binds a wildcard `[::]:0` socket, which is dual-stack on Linux, so the
/// kernel only picks a port no socket of either family holds, then
/// releases it. Use it instead of port 0 when a test binds a hostname that
/// resolves to several addresses: with port 0 the port picked for the
/// first address may already be taken on the others.
#[cfg(any(test, feature = "test-utils"))]
pub fn free_dual_stack_port() -> u16 {
    let listener =
        std::net::TcpListener::bind(std::net::SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)))
            .unwrap();
    listener.local_addr().unwrap().port()
}

/// A non-coinbase, non-witness transaction for template parser checks.
#[cfg(test)]
pub fn bch_template_transaction(index: u32) -> TemplateTransaction {
    let mut transaction = test_coinbase_transaction(1);
    transaction.input[0].previous_output.vout = index;
    transaction.input[0].witness.clear();
    transaction.output.truncate(1);
    let txid = transaction.compute_txid().to_string();
    TemplateTransaction {
        data: bitcoin::consensus::encode::serialize_hex(&transaction),
        txid: txid.clone(),
        hash: txid,
        depends: Vec::new(),
        fee: 0,
        sigops: 0,
        weight: 0,
    }
}

/// A BCH payout snapshot with distinct weights.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared() -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    test_bch_prepared_for_template(template)
}

/// Allocated native token and BCH template for API/interoperability fixtures.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_job_token_and_template() -> (Vec<u8>, Arc<BlockTemplate>) {
    let prepared = test_bch_prepared();
    (
        prepared
            .mining_job_token([0x11; 32], prepared.template().curtime)
            .unwrap(),
        Arc::clone(prepared.template()),
    )
}

/// Apply the reusable BCH payout snapshot to an externally supplied template.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared_for_template(template: BlockTemplate) -> Arc<PreparedNotifyParams> {
    let first = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        bitcoin::Network::Regtest,
    ));
    let second = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([2; 20]),
        bitcoin::Network::Regtest,
    ));
    let weights = HashMap::from([(first, 1), (second, 3)]);
    test_bch_prepared_with_weights(template, weights)
}

/// The reusable BCH payout snapshot on a node that donates `donation` basis
/// points to the example regtest donation address and takes `fee` basis
/// points to `fee_address`.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared_with_cuts(
    donation: Option<u16>,
    fee_address: Option<PayoutAddress>,
    fee: Option<u16>,
) -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let first = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        bitcoin::Network::Regtest,
    ));
    let second = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([2; 20]),
        bitcoin::Network::Regtest,
    ));
    let weights = HashMap::from([(first, 1), (second, 3)]);
    let donation_address = donation.map(|_| {
        crate::config::example_donation_address(crate::config::BitcoinCashNetwork::Regtest)
    });
    test_bch_prepared_with_weights_and_cuts(
        template,
        weights,
        (donation_address, donation),
        (fee_address, fee),
        None,
    )
}

/// Two synthetic tokens with Pickaxe's token A and B fields (PR #70,
/// `docs/merge-mining.md`): categories 11 and 22 x 32, batons `51` and `52`,
/// states aa and bb x 32. A's target `0x207fffff` is met by about half of
/// all hashes, B's `0x1f00ffff` by about one in 2^24.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_merge_token_set() -> Arc<TokenSet> {
    use bitcoin::hashes::sha256d;
    Arc::new(
        TokenSet::new(vec![
            MergeMinedToken {
                category: [0x11; 32],
                lock_hash: sha256d::Hash::hash(&[0x51]).to_byte_array(),
                state_hash: [0xaa; 32],
                target_bits: 0x207f_ffff,
                max_height: 16,
            },
            MergeMinedToken {
                category: [0x22; 32],
                lock_hash: sha256d::Hash::hash(&[0x52]).to_byte_array(),
                state_hash: [0xbb; 32],
                target_bits: 0x1f00_ffff,
                max_height: 16,
            },
        ])
        .unwrap(),
    )
}

/// The BCH payout snapshot of [`test_bch_prepared_with_cuts`] on a node
/// that merge-mines `tokens` for every miner: its payouts follow the token
/// share's limit and each miner's job carries their own root.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared_with_tokens(
    tokens: Arc<TokenSet>,
    donation: Option<u16>,
    fee_address: Option<PayoutAddress>,
    fee: Option<u16>,
) -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    let first = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([1; 20]),
        bitcoin::Network::Regtest,
    ));
    let second = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([2; 20]),
        bitcoin::Network::Regtest,
    ));
    let weights = HashMap::from([(first, 1), (second, 3)]);
    let donation_address = donation.map(|_| {
        crate::config::example_donation_address(crate::config::BitcoinCashNetwork::Regtest)
    });
    test_bch_prepared_with_weights_and_cuts(
        template,
        weights,
        (donation_address, donation),
        (fee_address, fee),
        Some(tokens),
    )
}

/// A BCH payout snapshot with `payee_count` distinct, equally weighted P2PKH payees.
///
/// Exercises full coinbases through the same hybrid split and job builder as
/// smaller fixtures, including channel transport limits below BCH's limit.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared_with_payee_count(payee_count: u32) -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    test_bch_prepared_with_weights(template, test_bch_payee_weights(payee_count))
}

/// A token-share payout snapshot with enough payees to exercise a payout
/// tree through both Stratum protocols and Job Declaration.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_bch_prepared_with_tree_payees(payee_count: u32) -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    test_bch_prepared_with_weights_and_cuts(
        template,
        test_bch_payee_weights(payee_count),
        (None, None),
        (None, None),
        Some(test_merge_token_set()),
    )
}

/// Distinct equal-weight payees for coinbase size and tree fixtures.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn test_bch_payee_weights(payee_count: u32) -> HashMap<PayoutAddress, u128> {
    let mut weights = HashMap::with_capacity(payee_count as usize);
    for payee_index in 0..payee_count {
        let mut key_hash = [0; 20];
        key_hash[..4].copy_from_slice(&payee_index.to_le_bytes());
        let address = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array(key_hash),
            bitcoin::Network::Regtest,
        ));
        weights.insert(address, 1);
    }
    weights
}

/// Build a reusable BCH payout snapshot for the supplied template and weights.
#[cfg(any(test, feature = "test-utils"))]
fn test_bch_prepared_with_weights(
    template: BlockTemplate,
    weights: HashMap<PayoutAddress, u128>,
) -> Arc<PreparedNotifyParams> {
    test_bch_prepared_with_weights_and_cuts(template, weights, (None, None), (None, None), None)
}

/// A BCH payout snapshot for `template` and `weights` on a node taking the
/// given donation and fee, each an address and basis points, and
/// merge-mining `merge_tokens` for every miner when given.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn test_bch_prepared_with_weights_and_cuts(
    template: BlockTemplate,
    weights: HashMap<PayoutAddress, u128>,
    donation: (Option<PayoutAddress>, Option<u16>),
    fee: (Option<PayoutAddress>, Option<u16>),
    merge_tokens: Option<Arc<TokenSet>>,
) -> Arc<PreparedNotifyParams> {
    test_bch_prepared_on(
        BlockHash::from_byte_array([0x33; 32]),
        template,
        PplnsWeights::without_levels(weights),
        donation,
        fee,
        merge_tokens,
    )
}

/// [`test_bch_prepared`] built on the share `anchor` with `weights` instead
/// of the fixture's two payees: the snapshot a node stores for a token once
/// it has computed the window at that share.
#[cfg(test)]
pub(crate) fn test_bch_prepared_anchored(
    anchor: BlockHash,
    weights: PplnsWeights,
) -> Arc<PreparedNotifyParams> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../bitcoindrpc/test_data/bchn-regtest-template.json"
    ))
    .unwrap();
    test_bch_prepared_on(anchor, template, weights, (None, None), (None, None), None)
}

/// [`test_bch_prepared`] built on the share `anchor` instead: the params a
/// node publishes for the same template once a new share arrives.
#[cfg(test)]
pub(crate) fn test_bch_prepared_on_anchor(anchor: BlockHash) -> Arc<PreparedNotifyParams> {
    let prepared = test_bch_prepared();
    test_bch_prepared_on(
        anchor,
        prepared.template().as_ref().clone(),
        prepared.pplns_weights().unwrap().clone(),
        (None, None),
        (None, None),
        None,
    )
}

/// The builder of [`test_bch_prepared`]'s snapshot on a chain whose minimum
/// is `bits` and whose weak shares meet `weak_bits`. Its shares carry the
/// weak ratio of a share mined on one of [`TestShareBlockBuilder`]'s.
#[cfg(test)]
pub(crate) fn test_bch_prepared_with_targets(
    bits: CompactTarget,
    weak_bits: CompactTarget,
) -> PreparedNotifyParamsBuilder {
    let prepared = test_bch_prepared();
    test_bch_prepared_builder(
        prepared.prev_share_blockhash(),
        prepared.template().as_ref().clone(),
        prepared.pplns_weights().unwrap().clone(),
        (None, None),
        (None, None),
        None,
    )
    .bits(bits)
    .weak_shares(crate::shares::weak::WEAK_RATIO_MAX, Vec::new(), 0)
    .weak_target(Some(bitcoin::Target::from_compact(weak_bits)))
}

/// [`test_bch_prepared_with_weights_and_cuts`] on the share `anchor`.
#[cfg(any(test, feature = "test-utils"))]
fn test_bch_prepared_on(
    anchor: BlockHash,
    template: BlockTemplate,
    weights: PplnsWeights,
    donation: (Option<PayoutAddress>, Option<u16>),
    fee: (Option<PayoutAddress>, Option<u16>),
    merge_tokens: Option<Arc<TokenSet>>,
) -> Arc<PreparedNotifyParams> {
    Arc::new(
        test_bch_prepared_builder(anchor, template, weights, donation, fee, merge_tokens)
            .build()
            .unwrap(),
    )
}

/// The builder behind the BCH payout snapshots, for a test that changes what
/// they leave at a default.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn test_bch_prepared_builder(
    anchor: BlockHash,
    template: BlockTemplate,
    weights: PplnsWeights,
    (donation_address, donation): (Option<PayoutAddress>, Option<u16>),
    (fee_address, fee): (Option<PayoutAddress>, Option<u16>),
    merge_tokens: Option<Arc<TokenSet>>,
) -> PreparedNotifyParamsBuilder {
    let payout_split =
        PayoutSplit::for_chain(crate::config::Chain::BitcoinCash, merge_tokens.is_some());
    let outputs = build_pplns_outputs(
        template.coinbasevalue,
        &weights,
        &donation_address,
        donation,
        &fee_address,
        fee,
        payout_split,
    )
    .unwrap();
    PreparedNotifyParamsBuilder::new(Arc::new(template), outputs, b"P2Poolv2", true)
        .share_chain_id(Some(test_share_chain_id()))
        .pplns_weights(Some(weights))
        .payout_split(payout_split)
        .prev_share_blockhash(anchor)
        .bits(CompactTarget::from_consensus(0x2100ffff))
        .donation_address(donation_address)
        .donation(donation)
        .fee_address(fee_address)
        .fee(fee)
        .include_merge_mining(true)
        .merge_tokens(merge_tokens)
        .miner_donations(Some(crate::config::example_donation_address(
            crate::config::BitcoinCashNetwork::Regtest,
        )))
}

/// The token leaves a Full-Template declarator paid to P2PKH(22 x 20)
/// discloses for a job on `token`: [`test_merge_token_set`]'s tokens, each
/// paying the declarator, with the token terms' donation and fee as their
/// split, as the node requires.
#[cfg(test)]
pub(crate) fn test_bch_declared_leaves(token: &[u8]) -> MinerTokenJob {
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        bitcoin::Network::Regtest,
    ));
    let terms = ShareCommitment::from_mining_job_token(
        token,
        payout.clone(),
        ShareOwner::CashP2pkh([0x22; 20]),
    )
    .unwrap();
    let split = crate::stratum::work::prepared_notify::token_split(
        &terms.donation_address,
        terms.donation,
        &terms.fee_address,
        terms.fee,
    )
    .unwrap();
    test_merge_token_set().miner_job(payout.script_pubkey().as_bytes(), split)
}

/// Build the client side of a BCH declared job. A Full-Template job
/// merge-mines [`test_bch_declared_leaves`] and discloses them; a
/// Coinbase-only job, which cannot disclose leaves, carries the empty
/// commitment.
#[cfg(test)]
pub(crate) fn test_bch_custom_job(
    prepared: Arc<PreparedNotifyParams>,
    token: Vec<u8>,
    transactions: Vec<Transaction>,
    full: bool,
    value: u64,
) -> (Vec<u8>, DeclaredJob) {
    let (merge_mining, disclosure) = if full {
        let leaves = test_bch_declared_leaves(&token);
        (leaves.commitment, leaves.disclosure())
    } else {
        (MergeMiningCommitment::empty(), Disclosure::default())
    };
    test_bch_custom_job_with_leaves(
        prepared,
        token,
        transactions,
        full,
        value,
        merge_mining,
        disclosure,
    )
}

/// A declared job with a caller-selected auxiliary commitment and no
/// disclosed leaves, for building its bytes and proofs.
#[cfg(test)]
pub(crate) fn test_bch_custom_job_with_aux(
    prepared: Arc<PreparedNotifyParams>,
    token: Vec<u8>,
    transactions: Vec<Transaction>,
    full: bool,
    value: u64,
    merge_mining: MergeMiningCommitment,
) -> (Vec<u8>, DeclaredJob) {
    test_bch_custom_job_with_leaves(
        prepared,
        token,
        transactions,
        full,
        value,
        merge_mining,
        Disclosure::default(),
    )
}

/// A declared job with a caller-selected auxiliary commitment and the
/// leaves its declaration discloses.
#[cfg(test)]
pub(crate) fn test_bch_custom_job_with_leaves(
    prepared: Arc<PreparedNotifyParams>,
    token: Vec<u8>,
    transactions: Vec<Transaction>,
    full: bool,
    value: u64,
    merge_mining: MergeMiningCommitment,
    disclosure: Disclosure,
) -> (Vec<u8>, DeclaredJob) {
    let descriptor = BchCoinbase {
        prefix: test_declared_script_prefix(prepared.template().height),
        merge_mining,
    };
    test_bch_custom_job_with_descriptor(
        prepared,
        token,
        transactions,
        full,
        value,
        descriptor,
        disclosure,
    )
}

/// A Coinbase-only declared job paying the whole template, with the
/// caller's scriptSig `prefix` in place of the tagged test prefix.
#[cfg(test)]
pub(crate) fn test_bch_custom_job_with_prefix(
    prepared: Arc<PreparedNotifyParams>,
    token: Vec<u8>,
    prefix: Vec<u8>,
) -> (Vec<u8>, DeclaredJob) {
    let value = prepared.template().coinbasevalue;
    let descriptor = BchCoinbase {
        prefix,
        merge_mining: MergeMiningCommitment::empty(),
    };
    test_bch_custom_job_with_descriptor(
        prepared,
        token,
        vec![],
        false,
        value,
        descriptor,
        Disclosure::default(),
    )
}

/// A declared job whose coinbase follows `descriptor`: its scriptSig
/// prefix and auxiliary commitment.
#[cfg(test)]
fn test_bch_custom_job_with_descriptor(
    prepared: Arc<PreparedNotifyParams>,
    token: Vec<u8>,
    transactions: Vec<Transaction>,
    full: bool,
    value: u64,
    descriptor: BchCoinbase,
    disclosure: Disclosure,
) -> (Vec<u8>, DeclaredJob) {
    let template = prepared.template();
    let merge_mining = descriptor.merge_mining;
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        bitcoin::Network::Regtest,
    ));
    let mut commitment =
        ShareCommitment::from_mining_job_token(&token, payout, ShareOwner::CashP2pkh([0x22; 20]))
            .unwrap();
    commitment.bch_coinbase = Some(descriptor.clone());
    let coinbase = build_declared_coinbase(
        &prepared.declared_outputs(value, &merge_mining).unwrap(),
        u64::from(template.height),
        commitment.hash(),
        &EXTRANONCE_SEPARATOR,
        &descriptor,
    )
    .unwrap();
    let bytes = serialize(&coinbase);
    let nonce_offset = 42 + descriptor.prefix.len();
    let declaration = Declaration {
        version: template.version as u32,
        prefix: bytes[..nonce_offset].to_vec(),
        suffix: bytes[nonce_offset + 12..].to_vec(),
        disclosure,
    };
    let mut selected = template.as_ref().clone();
    // The declarator's merkle path is over its own transactions, never a
    // light template's branch.
    selected.light = None;
    selected.transactions = transactions
        .iter()
        .map(|tx| TemplateTransaction {
            data: hex::encode(serialize(tx)),
            txid: tx.compute_txid().to_string(),
            hash: tx.compute_wtxid().to_string(),
            depends: vec![],
            fee: 0,
            sigops: 0,
            weight: 0,
        })
        .collect();
    let path_hashes = build_merkle_branches_for_template(&selected)
        .unwrap()
        .into_iter()
        .map(|hash| hash.to_byte_array())
        .collect::<Vec<_>>();
    let path = path_hashes
        .iter()
        .map(|hash| U256::new(hash).unwrap())
        .collect();
    let prev_hash = BlockHash::from_str(&template.previousblockhash)
        .unwrap()
        .to_byte_array();
    let outputs = serialize(&coinbase.output);
    let request = SetCustomMiningJob {
        channel_id: 1,
        request_id: 9,
        token: B0255::new(&token).unwrap(),
        version: template.version as u32,
        prev_hash: U256::new(&prev_hash).unwrap(),
        ntime_start: template.curtime,
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_tx_version: 2,
        coinbase_prefix: B0255::new(&descriptor.prefix).unwrap(),
        coinbase_tx_input_n_sequence: 0xffff_fffe,
        coinbase_tx_outputs: B064K::new(&outputs).unwrap(),
        coinbase_tx_locktime: template.height - 1,
        merkle_path: Seq0255::new(path).unwrap(),
    };
    (
        binary_sv2::to_bytes(request).unwrap(),
        DeclaredJob {
            prepared,
            transactions: full.then(|| Arc::new(transactions)),
            declaration: full.then_some(declaration),
        },
    )
}

/// The `RequestPayoutOutputs` payload a Job Declaration client sends for
/// `token` before declaring a job on `template`: the template's height,
/// previous block hash and bits, the `value` its coinbase pays out, its own
/// scriptSig `head`, and the names of the test declarator's coinbase tag,
/// [`TEST_DECLARED_OPERATOR`] and [`TEST_DECLARED_SUBVERSION`].
#[cfg(test)]
pub(crate) fn test_payout_outputs_request(
    request_id: u32,
    token: &[u8],
    template: &BlockTemplate,
    value: u64,
    head: &[u8],
) -> Vec<u8> {
    let prev_hash = BlockHash::from_str(&template.previousblockhash)
        .unwrap()
        .to_byte_array();
    binary_sv2::to_bytes(RequestPayoutOutputs {
        request_id,
        mining_job_token: B0255::new(token).unwrap(),
        available_payout_value: value,
        height: template.height,
        prev_hash: U256::new(&prev_hash).unwrap(),
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_script_head: B0255::new(head).unwrap(),
        operator_name: TEST_DECLARED_OPERATOR.try_into().unwrap(),
        node_subversion: TEST_DECLARED_SUBVERSION.try_into().unwrap(),
    })
    .unwrap()
}

/// The `VerifyPayoutOutputs` payload a client sends a second node for
/// `token`, which another node issued to `user_identifier`. The remaining
/// fields are the ones [`test_payout_outputs_request`] sends the issuer.
#[cfg(test)]
pub(crate) fn test_verify_payout_outputs_request(
    request_id: u32,
    token: &[u8],
    user_identifier: &str,
    template: &BlockTemplate,
    value: u64,
    head: &[u8],
) -> Vec<u8> {
    let prev_hash = BlockHash::from_str(&template.previousblockhash)
        .unwrap()
        .to_byte_array();
    let user_identifier: Str0255 = user_identifier.try_into().unwrap();
    binary_sv2::to_bytes(VerifyPayoutOutputs {
        request_id,
        mining_job_token: B0255::new(token).unwrap(),
        user_identifier,
        available_payout_value: value,
        height: template.height,
        prev_hash: U256::new(&prev_hash).unwrap(),
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_script_head: B0255::new(head).unwrap(),
        operator_name: TEST_DECLARED_OPERATOR.try_into().unwrap(),
        node_subversion: TEST_DECLARED_SUBVERSION.try_into().unwrap(),
    })
    .unwrap()
}

/// The `SetCustomMiningJob` a Job Declaration client that knows nothing of
/// P2Pool's coinbase builds from `success`, a `RequestPayoutOutputs.Success`:
/// the reply's coinbase version, scriptSig prefix, input sequence, lock time
/// and outputs, and its template's header fields with the Merkle path over
/// its own `transactions`.
#[cfg(test)]
pub(crate) fn test_custom_job_from_payout_outputs(
    success: &RequestPayoutOutputsSuccess,
    token: &[u8],
    template: &BlockTemplate,
    transactions: &[Transaction],
) -> Vec<u8> {
    let mut selected = template.clone();
    selected.light = None;
    selected.transactions = transactions
        .iter()
        .map(|transaction| TemplateTransaction {
            data: hex::encode(serialize(transaction)),
            txid: transaction.compute_txid().to_string(),
            hash: transaction.compute_wtxid().to_string(),
            depends: vec![],
            fee: 0,
            sigops: 0,
            weight: 0,
        })
        .collect();
    let path_hashes = build_merkle_branches_for_template(&selected)
        .unwrap()
        .into_iter()
        .map(|hash| hash.to_byte_array())
        .collect::<Vec<_>>();
    let path = path_hashes
        .iter()
        .map(|hash| U256::new(hash).unwrap())
        .collect();
    let prev_hash = BlockHash::from_str(&template.previousblockhash)
        .unwrap()
        .to_byte_array();
    binary_sv2::to_bytes(SetCustomMiningJob {
        channel_id: 1,
        request_id: 9,
        token: B0255::new(token).unwrap(),
        version: template.version as u32,
        prev_hash: U256::new(&prev_hash).unwrap(),
        ntime_start: template.curtime,
        nbits: CompactTarget::from_unprefixed_hex(&template.bits)
            .unwrap()
            .to_consensus(),
        coinbase_tx_version: success.coinbase_tx_version,
        coinbase_prefix: success.coinbase_prefix,
        coinbase_tx_input_n_sequence: success.coinbase_tx_input_n_sequence,
        coinbase_tx_outputs: success.coinbase_tx_outputs,
        coinbase_tx_locktime: success.coinbase_tx_locktime,
        merkle_path: Seq0255::new(path).unwrap(),
    })
    .unwrap()
}

/// The coinbase prefix and suffix around a 12-byte extranonce that a Job
/// Declaration client declares for `request`, as SV2 lays a coinbase out:
/// the version, one null-outpoint input whose scriptSig is the request's
/// prefix then the extranonce, the sequence, the outputs and the lock time.
#[cfg(test)]
pub(crate) fn test_declared_coinbase_parts(request: &SetCustomMiningJob) -> (Vec<u8>, Vec<u8>) {
    let script_prefix = request.coinbase_prefix.as_bytes();
    let mut prefix = Vec::with_capacity(42 + script_prefix.len());
    prefix.extend_from_slice(&request.coinbase_tx_version.to_le_bytes());
    prefix.push(1);
    prefix.extend_from_slice(&[0; 32]);
    prefix.extend_from_slice(&u32::MAX.to_le_bytes());
    prefix.push(u8::try_from(script_prefix.len() + 12).unwrap());
    prefix.extend_from_slice(script_prefix);
    let outputs = request.coinbase_tx_outputs.as_bytes();
    let mut suffix = Vec::with_capacity(8 + outputs.len());
    suffix.extend_from_slice(&request.coinbase_tx_input_n_sequence.to_le_bytes());
    suffix.extend_from_slice(outputs);
    suffix.extend_from_slice(&request.coinbase_tx_locktime.to_le_bytes());
    (prefix, suffix)
}

/// A mined regtest parent of a declared job committing two tokens at output
/// 0, and the proof of the first token's win, with that token's leaf. The
/// token's target is regtest's limit, which the solved header meets.
#[cfg(test)]
pub fn test_bch_auxpow() -> (AuxProof, TokenLeaf) {
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x22; 20]),
        bitcoin::Network::Regtest,
    ))
    .script_pubkey();
    let leaf = TokenLeaf::new(
        [0xa1; 32],
        &[0x51],
        [0xa2; 32],
        payout.as_bytes(),
        0x207f_ffff,
        [0; 32],
    );
    let other = TokenLeaf::new(
        [0xb1; 32],
        &[0x52],
        [0xb2; 32],
        payout.as_bytes(),
        0x207f_ffff,
        [0; 32],
    );
    let tree = AuxiliaryTree::build(&[leaf, other]).unwrap();
    let prepared = test_bch_prepared();
    let token = prepared
        .mining_job_token([1; 32], prepared.template().curtime)
        .unwrap();
    let value = prepared.template().coinbasevalue;
    let (mut request, _) =
        test_bch_custom_job_with_aux(prepared, token, vec![], false, value, tree.commitment);
    let request = SetCustomMiningJob::from_bytes(&mut request).unwrap();
    let proof = AuxProof::new(
        test_bch_solve_custom_job(&request, &[1; 4]),
        &test_bch_custom_coinbase(&request, &[1; 4]),
        &[],
        tree.commitment,
        &tree.branches[0],
    )
    .unwrap();
    (proof, leaf)
}

/// Disposable BCH mining context; keep the returned directories alive until the test ends.
#[cfg(test)]
pub(crate) async fn test_bch_stratum_context(
    rpc_url: &str,
) -> (StratumContext, EmissionReceiver, [TempDir; 2]) {
    let (emissions_tx, emissions_rx) = mpsc::channel(10);
    // P2Poolv2 mode never queues a Hydrapool PPLNS share.
    let (pplns_shares_tx, _pplns_shares_rx) = mpsc::channel(10);
    let stats_dir = tempdir().unwrap();
    let metrics = metrics::start_metrics(stats_dir.path().to_str().unwrap().to_string())
        .await
        .unwrap();
    let (chain_store_handle, store_dir) = setup_test_chain_store_handle(true).await;
    let ctx = StratumContext {
        found_block_submitter: FoundBlockSubmitter::single_attempt(),
        tracker_handle: start_tracker_actor(),
        bitcoindrpc_client: BitcoindRpcClient::new(rpc_url, "user", "pass").unwrap(),
        start_difficulty: 1,
        minimum_difficulty: 1,
        maximum_difficulty: None,
        ignore_difficulty: true,
        validate_addresses: true,
        emissions_tx,
        pplns_shares_tx,
        network: bitcoin::Network::Regtest,
        metrics,
        chain_store_handle,
        mode: PoolMode::P2poolv2,
        miner_address: None,
        share_chain: Chain::BitcoinCash,
        bch_share_network: Some(BchShareNetwork::Regtest),
        cash_share: Some([0x22; 20]),
        template_refresh_tx: None,
        merge_mining_logs: None,
        weak_share_tx: None,
        longer_jobs_budget: Arc::new(Mutex::new(LongerJobsBudget::default())),
    };
    (ctx, emissions_rx, [stats_dir, store_dir])
}

#[cfg(test)]
pub fn test_sv2_setup(protocol: Protocol, flags: u32) -> SetupConnection<'static> {
    SetupConnection {
        protocol,
        min_version: 2,
        max_version: 2,
        flags,
        endpoint_host: "127.0.0.1".try_into().unwrap(),
        endpoint_port: 0,
        vendor: "p2poolv2".try_into().unwrap(),
        hardware_version: "test".try_into().unwrap(),
        firmware: "test".try_into().unwrap(),
        device_id: "".try_into().unwrap(),
    }
}

/// Public disposable authority vectors, never an operator's signing key.
#[cfg(test)]
pub fn test_sv2_authority() -> Sv2Authority {
    let mut config = StratumConfig::new_for_test_default();
    config.sv2_port = Some(3336);
    config.sv2_authority_public_key =
        Some("9bDuixKmZqAJnrmP746n8zU1wyAQRrus7th9dxnkPg6RzQvCnan".to_string());
    config.sv2_authority_secret_key =
        Some("zmBEmPhqo3A92FkiLVvyCz6htc3e53ph3ZbD4ASqGaLjwnFLi".to_string());
    config.parse().unwrap().sv2_authority().unwrap()
}

/// Reconstruct the declared coinbase with a zero-filled downstream extranonce.
#[cfg(test)]
pub fn test_bch_custom_coinbase(
    request: &SetCustomMiningJob,
    extranonce_prefix: &[u8],
) -> Transaction {
    let mut script = request.coinbase_prefix.as_bytes().to_vec();
    script.extend_from_slice(extranonce_prefix);
    script.extend_from_slice(&[0; 8]);
    Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::from_consensus(request.coinbase_tx_locktime),
        input: vec![bitcoin::TxIn {
            previous_output: bitcoin::OutPoint::null(),
            script_sig: bitcoin::ScriptBuf::from_bytes(script),
            sequence: bitcoin::Sequence(request.coinbase_tx_input_n_sequence),
            witness: bitcoin::Witness::new(),
        }],
        output: deserialize(request.coinbase_tx_outputs.as_bytes()).unwrap(),
    }
}

/// Reconstruct and solve the declared regtest header as an extended-channel miner.
#[cfg(test)]
pub fn test_bch_solve_custom_job(request: &SetCustomMiningJob, extranonce_prefix: &[u8]) -> Header {
    let coinbase = test_bch_custom_coinbase(request, extranonce_prefix);
    let branches = request
        .merkle_path
        .iter()
        .map(|hash| TxMerkleNode::from_byte_array(*hash.as_array()))
        .collect::<Vec<_>>();
    let mut header = Header {
        version: bitcoin::block::Version::from_consensus(request.version as i32),
        prev_blockhash: BlockHash::from_byte_array(*request.prev_hash.as_array()),
        merkle_root: compute_merkle_root_from_branches(coinbase.compute_txid(), &branches),
        time: request.ntime_start,
        bits: CompactTarget::from_consensus(request.nbits),
        nonce: 0,
    };
    while !bitcoin::Target::from_compact(header.bits).is_met_by(header.block_hash()) {
        header.nonce = header.nonce.checked_add(1).unwrap();
        assert!(
            header.nonce < 10000,
            "fixture must use the easy regtest target"
        );
    }
    header
}

/// Setup returns both chain handle and tempdir (tempdir must stay alive)
///
/// Optionally starts the writer background task. Some tests that use
/// single threaded tokio runtime for timeout testing don't want to
/// start the bg task
#[cfg(any(test, feature = "test-utils"))]
pub async fn setup_test_chain_store_handle(start_writer: bool) -> (ChainStoreHandle, TempDir) {
    let temp_dir = tempdir().unwrap();
    let store = Arc::new(Store::new(temp_dir.path().to_str().unwrap().to_string(), false).unwrap());
    let (write_tx, write_rx) = write_channel();

    // Spawn store writer
    let store_writer = StoreWriter::new(store.clone(), write_rx);
    if start_writer {
        tokio::task::spawn_blocking(move || store_writer.run());
    }

    let store_handle = StoreHandle::new(store, write_tx);
    let chain_handle = ChainStoreHandle::new(store_handle, bitcoin::Network::Signet);
    (chain_handle, temp_dir)
}

/// Like `setup_test_chain_store_handle(true)`, for a Bitcoin Cash node on
/// `network`: the store has Bitcoin Cash's depths and the handle names the
/// network.
#[cfg(any(test, feature = "test-utils"))]
pub async fn setup_test_bitcoin_cash_chain_store_handle(
    network: BitcoinCashNetwork,
) -> (ChainStoreHandle, TempDir) {
    let temp_dir = tempdir().unwrap();
    let store = Arc::new(
        Store::new(temp_dir.path().to_str().unwrap().to_string(), false)
            .unwrap()
            .with_chain(crate::config::Chain::BitcoinCash),
    );
    let (write_tx, write_rx) = write_channel();

    let store_writer = StoreWriter::new(store.clone(), write_rx);
    tokio::task::spawn_blocking(move || store_writer.run());

    let store_handle = StoreHandle::new(store, write_tx);
    let chain_handle = ChainStoreHandle::new(store_handle, network.legacy_network())
        .with_bitcoin_cash_network(Some(network));
    (chain_handle, temp_dir)
}

/// Persist a linear chain of headers in one batch, without block bodies or
/// height indexes. The returned hashes run from newest to genesis, and
/// `decorate` receives that same depth for each header before it is hashed.
/// Useful for testing ancestry readers independently of chain organisation.
#[cfg(any(test, feature = "test-utils"))]
pub fn store_test_header_chain(
    chain_store_handle: &ChainStoreHandle,
    template: &ShareHeader,
    length: u32,
    mut decorate: impl FnMut(u32, &mut ShareHeader),
) -> Vec<BlockHash> {
    let store = chain_store_handle.store_handle().store();
    let mut batch = Store::get_write_batch();
    let mut parent_hash = BlockHash::all_zeros();
    let mut hashes = Vec::with_capacity(length as usize);
    for depth in (0..length).rev() {
        let mut header = template.clone();
        decorate(depth, &mut header);
        header.prev_share_blockhash = parent_hash;
        parent_hash = header.block_hash();
        store.add_share_header(&header, &mut batch).unwrap();
        hashes.push(parent_hash);
    }
    store.commit_batch(batch).unwrap();
    hashes.reverse();
    hashes
}

/// Mark stored headers confirmed in one batch: `hashes`, oldest first, at
/// consecutive heights from `first_height`. Each gets what readers of the
/// confirmed chain need, its height entry and its metadata, without
/// organising the chain, so a test may confirm only the shares it is about.
#[cfg(any(test, feature = "test-utils"))]
pub fn confirm_test_headers(
    chain_store_handle: &ChainStoreHandle,
    first_height: u32,
    hashes: &[BlockHash],
) {
    let store = chain_store_handle.store_handle().store();
    let mut batch = Store::get_write_batch();
    for (height, hash) in (first_height..).zip(hashes) {
        store.put_confirmed_entry(height, hash, &mut batch).unwrap();
        let metadata = BlockMetadata {
            expected_height: Some(height),
            chain_work: bitcoin::Work::from_hex("0x00").unwrap(),
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        store
            .update_block_metadata(hash, &metadata, &mut batch)
            .unwrap();
    }
    store.commit_batch(batch).unwrap();
}

/// Store a best chain of Bitcoin Cash headers from height `lowest` up, dated
/// `times`. Nothing else in them is real, and none names its parent.
#[cfg(any(test, feature = "test-utils"))]
pub fn store_test_bch_chain(store: &Store, lowest: u32, times: &[u32]) {
    let chain: Vec<KnownBchHeader> = (lowest..)
        .zip(times)
        .map(|(height, time)| KnownBchHeader {
            height,
            header: Header {
                version: bitcoin::block::Version::TWO,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: *time,
                bits: CompactTarget::from_consensus(0x1d00ffff),
                nonce: height,
            },
            ticks: 0,
            next_interval: 600,
        })
        .collect();
    let index: Vec<(u32, BlockHash)> = chain
        .iter()
        .map(|known| (known.height, known.block_hash()))
        .collect();
    let tip = chain.last().unwrap().height;
    store.add_bch_headers(&chain).unwrap();
    store.set_bch_best_chain(&index, tip).unwrap();
}

#[cfg(any(test, feature = "test-utils"))]
pub fn genesis_for_tests() -> ShareBlock {
    TestShareBlockBuilder::new().build()
}

/// Store a block, organise its header, mark it BlockValid and run
/// confirmation, as a node does once a block passes validation.
#[cfg(any(test, feature = "test-utils"))]
pub async fn confirm_test_block(chain_store_handle: &ChainStoreHandle, block: &ShareBlock) {
    chain_store_handle
        .add_share_block(block.clone())
        .await
        .unwrap();
    chain_store_handle
        .organise_header(block.header.clone())
        .await
        .unwrap();
    chain_store_handle
        .mark_block_valid(block.block_hash())
        .await
        .unwrap();
    chain_store_handle.organise_block().await.unwrap();
}

/// A transaction with one input spending `spent` and one output paying
/// `value` sats to an empty script.
///
/// Tests add it after a block's coinbase to give the block a transaction no
/// other block has. Each `(spent, value)` pair gives a different txid.
///
/// The store looks up `spent` when it stores the block, so `spent` must be
/// an output stored earlier: another block's coinbase output
/// (`coinbase_outpoint`) or funding output (`funding_outpoint`).
#[cfg(any(test, feature = "test-utils"))]
pub fn test_funding_transaction(spent: bitcoin::OutPoint, value: u64) -> bitcoin::Transaction {
    bitcoin::Transaction {
        version: bitcoin::transaction::Version::ONE,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![bitcoin::TxIn {
            previous_output: spent,
            script_sig: bitcoin::ScriptBuf::new(),
            sequence: bitcoin::Sequence::MAX,
            witness: bitcoin::Witness::new(),
        }],
        output: vec![bitcoin::TxOut {
            value: bitcoin::Amount::from_sat(value),
            script_pubkey: bitcoin::ScriptBuf::new(),
        }],
    }
}

/// Output 0 of `block`'s coinbase: its payout to the miner.
#[cfg(any(test, feature = "test-utils"))]
pub fn coinbase_outpoint(block: &ShareBlock) -> bitcoin::OutPoint {
    bitcoin::OutPoint::new(block.transactions[0].compute_txid(), 0)
}

/// Output 0 of the funding transaction that `build_confirmed_test_chain`
/// puts after `block`'s coinbase. Its script is empty, so spending it touches
/// no miner's script history.
#[cfg(any(test, feature = "test-utils"))]
pub fn funding_outpoint(block: &ShareBlock) -> bitcoin::OutPoint {
    bitcoin::OutPoint::new(block.transactions[1].compute_txid(), 0)
}

/// The output the funding transaction of the chain block at `height` spends:
/// the genesis coinbase for block 1, else the previous block's funding
/// output. `blocks` holds the chain built so far, genesis at 0.
#[cfg(any(test, feature = "test-utils"))]
pub fn chain_funding_source(blocks: &[ShareBlock], height: usize) -> bitcoin::OutPoint {
    if height == 1 {
        coinbase_outpoint(&blocks[0])
    } else {
        funding_outpoint(&blocks[height - 1])
    }
}

/// Set up `genesis_for_tests` and confirm a linear chain of `length` blocks
/// above it.
///
/// The block at height `h` carries a `test_funding_transaction` of `h` sats
/// spending `chain_funding_source`, so every block holds a transaction no
/// other block has and only block 1 spends a miner's output, and a one-node
/// coinbase merkle branch of byte `h`, so every block's stored branch is
/// distinct and non-empty. Returns the blocks indexed by height, genesis at 0.
///
/// Block `h` is stamped `1_700_000_000 + h` (November 2023), far older than
/// `MAX_TIP_AGE_SECS`, so `ChainStoreHandle::is_current()` is false on this
/// chain: the node counts as still syncing. Tests that need a current tip
/// must stamp blocks near the system clock instead.
#[cfg(any(test, feature = "test-utils"))]
pub async fn build_confirmed_test_chain(
    chain_store_handle: &ChainStoreHandle,
    length: usize,
) -> Vec<ShareBlock> {
    let genesis = genesis_for_tests();
    chain_store_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();
    let mut blocks = Vec::with_capacity(length + 1);
    blocks.push(genesis);
    for height in 1..=length {
        let mut block = TestShareBlockBuilder::new()
            .prev_share_blockhash(blocks[height - 1].block_hash().to_string())
            .time(1_700_000_000 + height as u32)
            .add_transaction(test_funding_transaction(
                chain_funding_source(&blocks, height),
                height as u64,
            ))
            .build();
        block.template_merkle_branches = vec![TxMerkleNode::from_byte_array([height as u8; 32])];
        confirm_test_block(chain_store_handle, &block).await;
        blocks.push(block);
    }
    blocks
}

/// Set up `genesis_for_tests` and confirm `length` shares above it, the first
/// owned by `first_share_owner` and the rest by the builder's default owner.
/// See `build_confirmed_chain_owned_by`.
#[cfg(any(test, feature = "test-utils"))]
pub async fn build_confirmed_chain_owned_from(
    chain_store_handle: &ChainStoreHandle,
    first_share_owner: ShareOwner,
    length: usize,
) -> Vec<ShareBlock> {
    build_confirmed_chain_owned_by(chain_store_handle, length, |height| {
        (height == 1).then_some(first_share_owner)
    })
    .await
}

/// Set up `genesis_for_tests` and confirm `length` shares above it, each owned
/// by the `owner_of` its height, or by the builder's default owner.
///
/// A share's coinbase output, one share unit, becomes spendable once the chain
/// is `BCH_COINBASE_MATURITY` shares above it. Each share carries its coinbase
/// alone and a distinct time. Returns the blocks indexed by height, genesis at
/// 0.
#[cfg(any(test, feature = "test-utils"))]
pub async fn build_confirmed_chain_owned_by(
    chain_store_handle: &ChainStoreHandle,
    length: usize,
    owner_of: impl Fn(usize) -> Option<ShareOwner>,
) -> Vec<ShareBlock> {
    let genesis = genesis_for_tests();
    chain_store_handle
        .init_or_setup_genesis(genesis.clone())
        .await
        .unwrap();
    let mut blocks = Vec::with_capacity(length + 1);
    blocks.push(genesis);
    for height in 1..=length {
        let builder = TestShareBlockBuilder::new()
            .prev_share_blockhash(blocks[height - 1].block_hash().to_string())
            .time(1_700_000_000 + height as u32);
        let builder = match owner_of(height) {
            Some(owner) => builder.share_owner(owner),
            None => builder,
        };
        let block = builder.build();
        confirm_test_block(chain_store_handle, &block).await;
        blocks.push(block);
    }
    blocks
}

/// Seed `length` confirmed shares above a freshly initialised genesis in one
/// batch: headers and the confirmed index only, no block bodies and no
/// organisation. Returns the blocks indexed by height, genesis at 0.
///
/// The tip (height `length`) is stamped `newest_time` and each share one
/// `interval_secs` older than its child, and the genesis is stamped one
/// further interval back, so the whole chain reads like a live chain's
/// timestamps to header and height readers -- the sharechain series walk,
/// for one. A seeded share carries no coinbase and no transactions, so a
/// test that spends or validates blocks must build them with
/// `build_confirmed_test_chain` instead.
#[cfg(any(test, feature = "test-utils"))]
pub async fn seed_confirmed_test_chain(
    chain_store_handle: &ChainStoreHandle,
    length: u32,
    newest_time: u32,
    interval_secs: u32,
) -> Vec<ShareBlock> {
    //* Stamp a genesis on the same timeline the seeded shares follow.
    let genesis_block = TestShareBlockBuilder::new()
        .time(newest_time.saturating_sub(length * interval_secs))
        .build();
    chain_store_handle
        .init_or_setup_genesis(genesis_block.clone())
        .await
        .unwrap();
    let mut blocks = Vec::with_capacity(length as usize + 1);
    blocks.push(genesis_block.clone());
    let mut prev_hash = genesis_block.block_hash();
    let store = chain_store_handle.store_handle().store();
    let mut batch = Store::get_write_batch();
    let mut chain_work = genesis_block.header.get_work();
    //* Link, stamp and index each share in the same batch.
    for height in 1..=length {
        let header = TestShareBlockBuilder::new()
            .prev_share_blockhash(prev_hash.to_string())
            .time(newest_time.saturating_sub((length - height) * interval_secs))
            .build()
            .header;
        prev_hash = header.block_hash();
        chain_work = chain_work + header.get_work();
        store.add_share_header(&header, &mut batch).unwrap();
        let metadata = BlockMetadata {
            expected_height: Some(height),
            chain_work,
            status: Status::BlockValid,
            chain: ChainMembership::Confirmed,
        };
        store
            .update_block_metadata(&prev_hash, &metadata, &mut batch)
            .unwrap();
        store
            .put_confirmed_entry(height, &prev_hash, &mut batch)
            .unwrap();
        blocks.push(ShareBlock {
            header,
            transactions: Vec::new(),
            template_merkle_branches: Vec::new(),
            bitcoin_coinbase: empty_bitcoin_coinbase(),
            weak_shares: Vec::new(),
            pruned_weak_shares: None,
        });
    }
    //* Name the seeded tip the confirmed top.
    store.set_top_confirmed_height(length, &mut batch);
    store.commit_batch(batch).unwrap();
    blocks
}

/// Build a share header with a specific miner pubkey and work level.
#[cfg(any(test, feature = "test-utils"))]
pub fn build_test_header(
    prev_hash: &str,
    miner_pubkey: &str,
    work: u32,
) -> crate::shares::share_block::ShareHeader {
    TestShareBlockBuilder::new()
        .prev_share_blockhash(prev_hash.to_string())
        .miner_pubkey(miner_pubkey)
        .work(work)
        .build()
        .header
}

/// Build a share header that references uncles.
#[cfg(any(test, feature = "test-utils"))]
pub fn build_test_header_with_uncles(
    prev_hash: &str,
    miner_pubkey: &str,
    work: u32,
    uncles: Vec<BlockHash>,
) -> crate::shares::share_block::ShareHeader {
    TestShareBlockBuilder::new()
        .prev_share_blockhash(prev_hash.to_string())
        .miner_pubkey(miner_pubkey)
        .work(work)
        .uncles(uncles)
        .build()
        .header
}

/// Parse a bitcoin address string into a checked Address for tests.
#[cfg(any(test, feature = "test-utils"))]
pub fn parse_address_from_string(address_str: &str) -> PayoutAddress {
    address_str.parse().unwrap()
}

#[cfg(any(test, feature = "test-utils"))]
pub const TEST_ANCHOR_TIME: u32 = 1_700_000_000;

/// On-schedule tip time for height 1: anchor_time + ideal_block_time * (height_delta + 1) = anchor_time + 20
#[cfg(any(test, feature = "test-utils"))]
pub const TEST_TIP_TIME: u32 = TEST_ANCHOR_TIME + 20;

/// Realistic coinbase timestamp for tests: Jan 1 2020 00:00:00 UTC in nanoseconds
#[cfg(any(test, feature = "test-utils"))]
pub const TEST_COINBASE_NSECS: u64 = 1_577_836_800_000_000_000;

/// The share chain of the test prepared params (`test_bch_prepared`),
/// written `zg690z`: the family of a genesis digest starting 12 34 56 and
/// the fork of a protocol digest starting 78 9a.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_share_chain_id() -> ShareChainId {
    ShareChainId::from_digest_starts([0x12, 0x34, 0x56], [0x78, 0x9a])
}

/// The operator name a test declarator sends for its coinbase tag.
#[cfg(test)]
pub(crate) const TEST_DECLARED_OPERATOR: &str = "miner";

/// The node subversion a test declarator sends for its coinbase tag.
#[cfg(test)]
pub(crate) const TEST_DECLARED_SUBVERSION: &str = "/Knuth:1.7.0/";

/// The coinbase tag a node writes for a test declarator: the operator
/// [`TEST_DECLARED_OPERATOR`], the node line of [`TEST_DECLARED_SUBVERSION`]
/// and the chain line of [`test_share_chain_id`].
#[cfg(test)]
pub(crate) const TEST_DECLARED_COINBASE_TAG: &[u8] = b"P2Poolv2\x0fminer\x0fKnuth 1.7.0\x0fzg690z";

/// The scriptSig head a test declarator sends at `height`: the height push.
#[cfg(test)]
pub(crate) fn test_declared_script_head(height: u32) -> Vec<u8> {
    Builder::new()
        .push_int(i64::from(height))
        .into_script()
        .into_bytes()
}

/// The scriptSig prefix a node answers a test declarator at `height`: the
/// height push, then [`TEST_DECLARED_COINBASE_TAG`].
#[cfg(test)]
pub(crate) fn test_declared_script_prefix(height: u32) -> Vec<u8> {
    Builder::new()
        .push_int(i64::from(height))
        .push_slice(PushBytesBuf::try_from(TEST_DECLARED_COINBASE_TAG.to_vec()).unwrap())
        .into_script()
        .into_bytes()
}

/// What a test weak share is mined on and pays (`build_test_weak_share`).
#[cfg(test)]
pub struct TestWeakShare<'a> {
    /// The share it is mined on.
    pub parent_hash: BlockHash,
    /// Its share target.
    pub bits: CompactTarget,
    /// Its minimum, `bits` for a job at the minimum.
    pub minimum: CompactTarget,
    /// Its weak ratio, one step from its parent's.
    pub weak_ratio: u32,
    /// The PPLNS window its coinbase pays, as the validator's window gives it.
    pub distribution: &'a HashMap<PayoutAddress, u128>,
    /// Its share time.
    pub time: u32,
    /// The nonce of its Bitcoin Cash header, which varies its hash.
    pub nonce: u32,
}

/// A Bitcoin Cash weak share (`shares::weak`) mined at `bits` on
/// `parent_hash`, whose coinbase pays `distribution` of 50 BCH exactly as
/// the validator rebuilds a no-token share's coinbase, and whose header's
/// merkle root is that coinbase's txid, with an empty branch. Its miner is
/// `CashP2pkh([0x33; 20])`, paid to the matching regtest P2PKH address. Its
/// hash is whatever its fields give: a test picks targets it meets or misses
/// whatever the hash.
#[cfg(test)]
pub fn build_test_weak_share(weak: TestWeakShare<'_>) -> crate::shares::weak::WeakShare {
    build_test_weak_share_paying(weak, 5_000_000_000)
}

/// A weak share as [`build_test_weak_share`] builds it, whose coinbase pays
/// `coinbase_value` satoshis instead of 50 BCH: one on another template of
/// the same Bitcoin Cash block, with other fees.
#[cfg(test)]
pub fn build_test_weak_share_paying(
    weak: TestWeakShare<'_>,
    coinbase_value: u64,
) -> crate::shares::weak::WeakShare {
    let wanted_bits = weak.bits;
    build_test_weak_share_with(weak, coinbase_value, wanted_bits)
}

/// A weak share as [`build_test_weak_share`] builds it, whose node wanted
/// `wanted_bits` for its miner instead of its own bits: easier than the weak
/// target it meets, it asks for an easier one
/// (`shares::weak::weak_share_asks`).
#[cfg(test)]
pub fn build_test_weak_share_wanting(
    weak: TestWeakShare<'_>,
    wanted_bits: CompactTarget,
) -> crate::shares::weak::WeakShare {
    build_test_weak_share_with(weak, 5_000_000_000, wanted_bits)
}

/// A weak share as [`build_test_weak_share`] builds it, paying
/// `coinbase_value` satoshis and committing `wanted_bits`.
#[cfg(test)]
fn build_test_weak_share_with(
    weak: TestWeakShare<'_>,
    coinbase_value: u64,
    wanted_bits: CompactTarget,
) -> crate::shares::weak::WeakShare {
    let owner = [0x33; 20];
    let payout: PayoutAddress = Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array(owner),
        bitcoin::Network::Regtest,
    )
    .into();
    let commitment = ShareCommitment {
        prev_share_blockhash: weak.parent_hash,
        uncles: Vec::new(),
        miner_bitcoin_address: payout,
        miner_address: ShareOwner::CashP2pkh(owner),
        share_witness_root: compute_witness_root(&[]),
        bits: weak.bits,
        time: weak.time,
        donation_address: None,
        donation: None,
        fee_address: None,
        fee: None,
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: weak.minimum,
        wanted_bits,
        band_cap: crate::shares::band::BAND_CAP_UNIT,
        payout_level: MIN_PAYOUT_LEVEL,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: weak.weak_ratio,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
    };
    let mut header = ShareHeader::from_commitment_and_header(
        commitment.clone(),
        Header {
            version: bitcoin::block::Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: weak.time,
            bits: CompactTarget::from_consensus(0x1d00_ffff),
            nonce: weak.nonce,
        },
        1,
        CoinbaseProof::default(),
    );
    let payouts = build_pplns_outputs(
        coinbase_value,
        &PplnsWeights::without_levels(weak.distribution.clone()),
        &None,
        None,
        &None,
        None,
        crate::accounting::payout::coinbase_budget::split_for_share(Chain::BitcoinCash, &header),
    )
    .expect("test weak share payouts");
    let coinbase = crate::stratum::work::coinbase::build_coinbase(
        bitcoin::transaction::Version::TWO,
        &payouts.outputs,
        header.bitcoin_height as i64,
        PushBytesBuf::from(&[0u8]),
        None,
        b"P2Poolv2",
        Some(commitment.hash()),
        TEST_COINBASE_NSECS,
        Some(&[0u8; 12]),
        Some(header.merge_mining_commitment()),
        payouts.tree_output().as_ref(),
    )
    .expect("test weak share coinbase");
    header.coinbase_proof = CoinbaseProof::from_coinbase(&coinbase, compute_witness_root(&[]))
        .expect("test weak share coinbase proof");
    header.bitcoin_header.merkle_root = coinbase.compute_txid().into();
    crate::shares::weak::WeakShare {
        header,
        coinbase_script_sig: coinbase.input[0].script_sig.clone(),
        coinbase_value,
        merkle_branch: Vec::new(),
    }
}

/// `share`, a Bitcoin Cash share, merge-mining `pool_merge_mining` when
/// given, with a Bitcoin Cash coinbase that pays `weights` of
/// `coinbase_value` exactly as the validator rebuilds it from a window
/// giving those weights: output 0 from the header's merge-mining fields, the
/// payouts and payout tree of the split they set, the donation and fee of
/// its header, and the commitment from its header. Its coinbase proof, its
/// merkle root (an empty branch) and its share coinbase all follow, so it
/// passes the admission gate of a Bitcoin Cash validator whose ceiling its
/// bits meet.
#[cfg(test)]
pub fn build_test_share_paying(
    mut share: ShareBlock,
    weights: &PplnsWeights,
    coinbase_value: u64,
    pool_merge_mining: Option<MergeMiningCommitment>,
) -> ShareBlock {
    share.header.pool_merge_mining = pool_merge_mining;
    let header = &share.header;
    let witness_root = header.coinbase_proof.share_witness_root;
    let payouts = build_pplns_outputs(
        coinbase_value,
        weights,
        &header.donation_address,
        header.donation,
        &header.fee_address,
        header.fee,
        crate::accounting::payout::coinbase_budget::split_for_share(Chain::BitcoinCash, header),
    )
    .expect("test share payouts");
    let coinbase = crate::stratum::work::coinbase::build_coinbase(
        bitcoin::transaction::Version::TWO,
        &payouts.outputs,
        header.bitcoin_height as i64,
        PushBytesBuf::from(&[0u8]),
        None,
        b"P2Poolv2",
        Some(ShareCommitment::from_share_header_and_root(header, witness_root).hash()),
        TEST_COINBASE_NSECS,
        Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
        Some(header.merge_mining_commitment()),
        payouts.tree_output().as_ref(),
    )
    .expect("test share coinbase");
    share.header.coinbase_proof =
        CoinbaseProof::from_coinbase(&coinbase, witness_root).expect("test share coinbase proof");
    share.header.bitcoin_header.merkle_root = coinbase.compute_txid().into();
    share.template_merkle_branches = Vec::new();
    share.transactions[0] = ShareTransaction(
        crate::shares::transactions::coinbase::build_sharechain_coinbase_for_witness_root(
            &share.header.miner_address,
            share.header.bitcoin_header.block_hash(),
            witness_root,
        ),
    );
    share.bitcoin_coinbase = coinbase;
    share
}

/// `share` as [`build_test_share_paying`] builds it, at the first nonce whose
/// hash meets its own bits, so it passes the proof-of-work check too.
#[cfg(test)]
pub fn build_mined_test_share_paying(
    share: ShareBlock,
    weights: &PplnsWeights,
    coinbase_value: u64,
    pool_merge_mining: Option<MergeMiningCommitment>,
) -> ShareBlock {
    // About every other nonce meets regtest's easiest target.
    (0u32..)
        .map(|nonce| {
            let mut mined = share.clone();
            mined.header.bitcoin_header.nonce = nonce;
            build_test_share_paying(mined, weights, coinbase_value, pool_merge_mining)
        })
        .find(|mined| {
            let hash = mined.header.bitcoin_header.block_hash();
            Target::from_compact(mined.header.bits).is_met_by(hash)
        })
        .expect("a nonce whose hash meets the bits")
}

/// Build a PoolDifficulty anchored on-schedule so that the target for a
/// parent at height 1 and time TEST_TIP_TIME is the anchor target (0x1b4188f5).
#[cfg(any(test, feature = "test-utils"))]
pub fn on_schedule_pool_difficulty() -> PoolDifficulty {
    PoolDifficulty::new(
        CompactTarget::from_consensus(0x1b4188f5),
        TEST_ANCHOR_TIME,
        0,
    )
}

/// Mine shares on `pool_difficulty` with one miner of constant hashrate and
/// return the last share mined, as the parent of the next share.
///
/// The first share builds on `start` and is mined at `first_share_time`.
/// Every share takes the miner's expected time at its target: the ideal
/// block time scaled by the share's difficulty over the difficulty of
/// `steady_target`, at which this miner makes one share per ideal block
/// time. A share never takes less than `minimum_interval` seconds, as when
/// every stratum submission already meets the share target. Intervals are
/// whole seconds, as share timestamps are. Mining stops with the first share
/// whose time reaches `until_time`.
#[cfg(test)]
pub fn mine_at_constant_hashrate(
    pool_difficulty: &PoolDifficulty,
    start: AsertParent,
    steady_target: CompactTarget,
    first_share_time: u32,
    minimum_interval: u32,
    until_time: u32,
) -> AsertParent {
    let steady_difficulty = Target::from_compact(steady_target).difficulty_float();
    let ideal_block_time = sim_overrides::ideal_block_time() as f64;
    let mut parent = start;
    let mut share_time = first_share_time;
    let mut reached_until_time = false;
    while !reached_until_time {
        let bits = pool_difficulty.calculate_target_clamped(parent);
        parent = AsertParent {
            height: parent.height + 1,
            time: share_time,
            bits,
            previous_time: parent.time,
        };
        reached_until_time = share_time >= until_time;
        let difficulty = Target::from_compact(bits).difficulty_float();
        let expected_interval = (ideal_block_time * difficulty / steady_difficulty).round() as u32;
        share_time += expected_interval.max(minimum_interval);
    }
    parent
}

/// Set up mock expectations on a MockChainStoreHandle and MockPoolDifficulty
/// for validate_with_pool_difficulty.
///
/// Configures get_asert_parent, get_share_header and get_block_metadata on
/// the chain store to return a genesis parent at height 0, and
/// calculate_target_clamped on the pool difficulty to return the given
/// target_bits.
#[cfg(test)]
pub fn setup_pool_difficulty_mocks(
    chain_store_handle: &mut MockChainStoreHandle,
    pool_difficulty: &mut MockPoolDifficulty,
    parent_hash: BlockHash,
    target_bits: u32,
) {
    chain_store_handle
        .expect_get_asert_parent()
        .with(mockall::predicate::eq(parent_hash))
        .returning(|_| {
            let genesis_header = genesis_for_tests().header;
            Ok(AsertParent::from_header(
                &genesis_header,
                0,
                genesis_header.time,
            ))
        });

    chain_store_handle
        .expect_get_share_header()
        .with(mockall::predicate::eq(parent_hash))
        .returning(move |_| Ok(genesis_for_tests().header));

    chain_store_handle
        .expect_get_block_metadata()
        .with(mockall::predicate::eq(parent_hash))
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: bitcoin::Work::from_hex("0x00").unwrap(),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });

    pool_difficulty
        .expect_calculate_target_clamped()
        .returning(move |_| CompactTarget::from_consensus(target_bits));
    pool_difficulty
        .expect_target_ceiling()
        .return_const(CompactTarget::from_consensus(MAX_POOL_TARGET));
}

#[cfg(test)]
use crate::shares::share_block::MAX_POOL_TARGET;

/// Set up mock expectations on a MockChainStoreHandle for
/// validate_header_chain in handle_share_headers.
///
/// Configures get_genesis_header, get_share_header, get_asert_parent and
/// get_block_metadata to return genesis-like data at height 0 with zero
/// chain work. This allows
/// single-header batches with bits = MAX_POOL_TARGET to pass ASERT validation.
#[cfg(test)]
pub fn setup_header_chain_validation_mocks(chain_store_handle: &mut MockChainStoreHandle) {
    let mut genesis_header = genesis_for_tests().header;
    genesis_header.bits = CompactTarget::from_consensus(MAX_POOL_TARGET);

    let genesis_for_genesis = genesis_header.clone();
    chain_store_handle
        .expect_get_genesis_header()
        .returning(move || Ok(genesis_for_genesis.clone()));

    let genesis_for_parent = genesis_header.clone();
    chain_store_handle
        .expect_get_share_header()
        .returning(move |_| Ok(genesis_for_parent.clone()));

    let genesis_for_asert = genesis_header.clone();
    chain_store_handle
        .expect_get_asert_parent()
        .returning(move |_| {
            Ok(AsertParent::from_header(
                &genesis_for_asert,
                0,
                genesis_for_asert.time,
            ))
        });

    chain_store_handle
        .expect_get_block_metadata()
        .returning(|_| {
            Ok(BlockMetadata {
                expected_height: Some(0),
                chain_work: bitcoin::Work::from_hex("0x00").unwrap(),
                status: Status::BlockValid,
                chain: ChainMembership::Confirmed,
            })
        });

    chain_store_handle
        .expect_get_block_metadata_batch()
        .returning(|hashes| {
            Ok(hashes
                .iter()
                .map(|hash| {
                    (
                        *hash,
                        BlockMetadata {
                            expected_height: Some(0),
                            chain_work: bitcoin::Work::from_hex("0x00").unwrap(),
                            status: Status::BlockValid,
                            chain: ChainMembership::Confirmed,
                        },
                    )
                })
                .collect())
        });
}

#[cfg(test)]
pub fn create_test_commitment() -> ShareCommitment {
    let pubkey = "020202020202020202020202020202020202020202020202020202020202020202"
        .parse::<CompressedPublicKey>()
        .unwrap();
    let btcaddress = PayoutAddress::from(Address::p2wpkh(&pubkey, bitcoin::Network::Signet));
    ShareCommitment {
        prev_share_blockhash: BlockHash::from_str(
            "0000000086704a35f17580d06f76d4c02d2b1f68774800675fb45f0411205bb4",
        )
        .unwrap(),
        uncles: vec![],
        miner_bitcoin_address: btcaddress,
        miner_address: make_test_share_program(1).into(),
        share_witness_root: compute_witness_root(&[]),
        // Use signet-easy target so test bitcoin headers can meet pool difficulty.
        bits: CompactTarget::from_consensus(0x1e0377ae),
        time: 1700000000,
        donation_address: None,
        donation: None,
        fee_address: None,
        fee: None,
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: CompactTarget::default(),
        wanted_bits: CompactTarget::default(),
        band_cap: 0,
        payout_level: 0,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: 0,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
    }
}

#[cfg(test)]
/// Generate a random hex string of specified length (defaults to 64 characters)
pub fn random_hex_string(length: usize, leading_zeroes: usize) -> String {
    let mut rng = rng();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes[..length / 2]);
    // Set the specified number of leading bytes to zero
    bytes.iter_mut().take(leading_zeroes).for_each(|b| *b = 0);
    bytes[..length / 2]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Pool target of the job inserted by `build_pool_job_submit`: the regtest
/// maximum, so a share meets it within a few nonces.
#[cfg(test)]
pub const EASY_POOL_BITS: u32 = 0x207fffff;

/// A block on a tracked job: its header and coinbase.
#[cfg(test)]
pub struct SolvedJob {
    pub header: bitcoin::block::Header,
    pub coinbase: bitcoin::Transaction,
}

/// Solve a tracked regtest job to its template's network target, using the
/// miner's extranonces: the job's coinbase with them, at the template's
/// version and `curtime`, with the first nonce that meets the target.
#[cfg(test)]
pub fn solve_job(job: &JobDetails, enonce1_hex: &str, enonce2_hex: &str) -> SolvedJob {
    let coinbase = crate::stratum::work::difficulty::validate::build_coinbase_from_components(
        &job.coinbase1,
        enonce1_hex,
        enonce2_hex,
        &job.coinbase2,
    )
    .unwrap();
    let merkle_root = crate::stratum::work::gbt::compute_merkle_root_from_branches(
        coinbase.compute_txid(),
        &job.template_merkle_branches,
    );
    let bits = bitcoin::CompactTarget::from_unprefixed_hex(&job.blocktemplate.bits).unwrap();
    let target = bitcoin::Target::from_compact(bits);
    let mut header = bitcoin::block::Header {
        version: bitcoin::block::Version::from_consensus(job.blocktemplate.version),
        prev_blockhash: job.blocktemplate.previousblockhash.parse().unwrap(),
        merkle_root,
        time: job.blocktemplate.curtime,
        bits,
        nonce: 0,
    };
    while header.validate_pow(target).is_err() {
        header.nonce += 1;
    }
    SolvedJob { header, coinbase }
}

/// [`solve_job`] as the Stratum V1 `mining.submit` a session sends.
#[cfg(all(test, feature = "stratum-v1"))]
pub fn solve_job_submit(
    job_id: JobId,
    job: &JobDetails,
    enonce1_hex: &str,
    enonce2_hex: &str,
) -> SimpleRequest<'static> {
    let solved = solve_job(job, enonce1_hex, enonce2_hex);
    SimpleRequest::new_submit(
        4,
        "worker".to_string(),
        format!("{:016x}", job_id.0),
        enonce2_hex.to_string(),
        format!("{:08x}", solved.header.time),
        format!("{:08x}", solved.header.nonce),
    )
}

/// Insert a job built by the pool's own notify path into `tracker` and return
/// a submit message for it whose share hash meets the job's pool target.
///
/// Captured stratum fixtures cannot produce a `CoinbaseProof`, because only a
/// coinbase built by this pool ends with a block-aligned commitment tail, so
/// tests of the share chain emission path use this instead. The job is built
/// from the regtest one-txn GBT fixture, pays `create_test_commitment`'s miner
/// bitcoin address, and has pool target `EASY_POOL_BITS`. Extranonce2 and
/// ntime are fixed; the nonce is ground until the share meets the pool target.
/// `enonce1_hex` must be the submitting session's extranonce1.
#[cfg(all(test, feature = "stratum-v1"))]
pub fn build_pool_job_submit(tracker: &JobTracker, enonce1_hex: &str) -> SimpleRequest<'static> {
    let template: BlockTemplate = serde_json::from_str(include_str!(
        "../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json"
    ))
    .unwrap();
    let template = Arc::new(template);
    let miner_bitcoin_address = create_test_commitment().miner_bitcoin_address;
    let output_distribution = vec![OutputPair {
        address: miner_bitcoin_address.clone(),
        amount: Amount::from_sat(template.coinbasevalue),
    }];
    let pool_bits = CompactTarget::from_consensus(EASY_POOL_BITS);
    let ntime_hex = format!("{:08x}", template.curtime);
    let prepared =
        PreparedNotifyParamsBuilder::new(template, output_distribution, b"test_pool", false)
            .bits(pool_bits)
            .build()
            .unwrap();
    build_notify_from_prepared(
        &prepared,
        Some(&miner_bitcoin_address),
        Some(ShareOwner::Taproot(
            make_test_share_address(1, bitcoin::Network::Signet).witness_program(),
        )),
        tracker,
    )
    .unwrap();

    let job_id = tracker.get_latest_job_id();
    let job = tracker.get_job(job_id).unwrap();
    let job_id_hex = format!("{:016x}", job_id.0);
    let pool_target = Target::from_compact(pool_bits);

    (0u32..)
        .map(|nonce| {
            SimpleRequest::new_submit(
                4,
                "worker".to_string(),
                job_id_hex.clone(),
                "0000000000000001".to_string(),
                ntime_hex.clone(),
                format!("{nonce:08x}"),
            )
        })
        .find(|submit| {
            validate_bitcoin_difficulty(&job, submit, enonce1_hex, DEFAULT_VERSION_MASK)
                .is_ok_and(|result| pool_target.is_met_by(result.header.block_hash()))
        })
        .unwrap()
}

/// A `mining.submit` of a share that wins a merge-mined token: a job on a
/// regtest node merge-mining [`test_merge_token_set`] for a miner paid to
/// P2PKH(12 x 20), with a 1% donation, inserted in `tracker`; the nonce is
/// ground until the share's hash meets token A's target (about half of all
/// hashes). Returns the submit and the job's id. `enonce1_hex` must be the
/// submitting session's extranonce1.
#[cfg(all(test, feature = "stratum-v1"))]
pub fn build_token_win_submit(
    tracker: &JobTracker,
    enonce1_hex: &str,
) -> (SimpleRequest<'static>, crate::stratum::work::tracker::JobId) {
    let prepared = test_bch_prepared_with_tokens(test_merge_token_set(), Some(100), None, None);
    let payout = PayoutAddress::from(Address::p2pkh(
        bitcoin::PubkeyHash::from_byte_array([0x12; 20]),
        bitcoin::Network::Regtest,
    ));
    let (job_id, _) = crate::stratum::work::prepared_notify::insert_miner_job(
        &prepared,
        Some(&payout),
        Some(ShareOwner::CashP2pkh([0x22; 20])),
        None,
        None,
        tracker,
    );
    let job = tracker.get_job(job_id).unwrap();
    let tokens = job.merge_tokens.clone().unwrap();
    let job_id_hex = format!("{:016x}", job_id.0);
    let ntime_hex = format!("{:08x}", job.blocktemplate.curtime);
    let submit = (0u32..)
        .map(|nonce| {
            SimpleRequest::new_submit(
                4,
                "worker".to_string(),
                job_id_hex.clone(),
                "0000000000000001".to_string(),
                ntime_hex.clone(),
                format!("{nonce:08x}"),
            )
        })
        .find(|submit| {
            validate_bitcoin_difficulty(&job, submit, enonce1_hex, DEFAULT_VERSION_MASK).is_ok_and(
                |result| {
                    !tokens
                        .wins(
                            &result.header,
                            &result.coinbase,
                            &job.template_merkle_branches,
                            None,
                            None,
                        )
                        .is_empty()
                },
            )
        })
        .unwrap();
    (submit, job_id)
}

/// The work in a captured fixture directory: the block template, the job's
/// coinbase parts, the extranonces, and the nTime and nonce of the share the
/// miner found on it. The fixtures were captured from a pool speaking Stratum
/// V1, so the job and share are read from its `notify.json`, `submit.json`
/// and `authorize_response.json`, as plain JSON.
#[cfg(test)]
pub struct StratumWorkFixture {
    pub template: BlockTemplate,
    pub coinbase1: String,
    pub coinbase2: String,
    pub enonce1: String,
    pub enonce2: String,
    pub ntime: u32,
    pub nonce: u32,
}

#[cfg(test)]
pub fn load_stratum_work_fixture(path: &str) -> StratumWorkFixture {
    let read = |name: &str| -> serde_json::Value {
        let file = std::fs::File::open(format!("{path}/{name}")).unwrap();
        serde_json::from_reader(file).unwrap()
    };
    let template: BlockTemplate = serde_json::from_value(read("template.json")).unwrap();
    let notify = read("notify.json");
    let submit = read("submit.json");
    let authorize_response = read("authorize_response.json");
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
    let hex_u32 =
        |value: &serde_json::Value| u32::from_str_radix(value.as_str().unwrap(), 16).unwrap();
    StratumWorkFixture {
        template,
        coinbase1: text(&notify["params"][2]),
        coinbase2: text(&notify["params"][3]),
        enonce1: text(&authorize_response["result"][1]),
        enonce2: text(&submit["params"][2]),
        ntime: hex_u32(&submit["params"][3]),
        nonce: hex_u32(&submit["params"][4]),
    }
}

/// A captured Stratum V1 work fixture as its messages: the template, the
/// notify, the share's submit and the authorize response.
#[cfg(all(test, feature = "stratum-v1"))]
pub fn load_valid_stratum_work_components(
    path: &str,
) -> (
    BlockTemplate,
    Notify,
    SimpleRequest<'static>,
    Response<'static>,
) {
    let notify_file = std::fs::File::open(format!("{path}/notify.json")).unwrap();
    let notify: Notify = serde_json::from_reader(notify_file).unwrap();

    let template_file = std::fs::File::open(format!("{path}/template.json")).unwrap();
    let template: BlockTemplate = serde_json::from_reader(template_file).unwrap();

    let submit_file = std::fs::File::open(format!("{path}/submit.json")).unwrap();
    let submit_json: serde_json::Value = serde_json::from_reader(submit_file).unwrap();

    let submit = SimpleRequest {
        method: "mining.submit".to_string().into(),
        params: std::borrow::Cow::Owned(
            submit_json["params"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| Some(v.as_str().unwrap().to_string()))
                .collect(),
        ),
        id: Some(stratum::messages::Id::Number(
            submit_json["id"].as_u64().unwrap(),
        )),
    };

    let authorize_file = std::fs::File::open(format!("{path}/authorize_response.json")).unwrap();
    let authorize_json: serde_json::Value = serde_json::from_reader(authorize_file).unwrap();
    let authorize_response = Response {
        id: Some(stratum::messages::Id::Number(
            authorize_json["id"].as_u64().unwrap(),
        )),
        result: authorize_json.get("result").cloned(),
        error: None,
    };

    (template, notify, submit, authorize_response)
}

#[cfg(test)]
pub fn build_block_from_work_components(path: &str, nsecs: u64) -> ShareBlock {
    let fixture = load_stratum_work_fixture(path);
    let template = fixture.template;

    let share_coinbase = test_coinbase_transaction(1);

    let miner_bitcoin_address = make_test_address(1);

    // Build template (non-coinbase) bitcoin transactions
    let template_transactions = template.decode_transactions().unwrap();

    // Build the share commitment and compute its hash
    let share_commitment = ShareCommitment {
        prev_share_blockhash: BlockHash::all_zeros(),
        uncles: vec![],
        miner_bitcoin_address: miner_bitcoin_address.clone(),
        miner_address: make_test_share_program(1).into(),
        share_witness_root: compute_witness_root(&[]),
        bits: CompactTarget::from_consensus(0x1b4188f5),
        time: 1700000000u32,
        donation_address: None,
        donation: None,
        fee_address: None,
        fee: None,
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: CompactTarget::default(),
        wanted_bits: CompactTarget::default(),
        band_cap: 0,
        payout_level: 0,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: 0,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
    };
    let commitment_hash = share_commitment.hash();

    // Build bitcoin coinbase with the commitment hash embedded in scriptSig
    let bitcoin_coinbase = build_bitcoin_coinbase_transaction(
        bitcoin::transaction::Version::TWO,
        &[OutputPair {
            address: miner_bitcoin_address.clone(),
            amount: bitcoin::Amount::from_sat(template.coinbasevalue),
        }],
        template.height as i64,
        PushBytesBuf::from(&[0u8]),
        template
            .default_witness_commitment
            .as_deref()
            .and_then(|hex_str| WitnessCommitment::from_hex(hex_str).ok())
            .as_ref(),
        b"P2Poolv2",
        Some(commitment_hash),
        nsecs,
        Some(&[0u8; EXTRANONCE1_SIZE + EXTRANONCE2_SIZE]),
    )
    .expect("Failed to build bitcoin coinbase for test");
    let coinbase_proof = CoinbaseProof::from_coinbase(&bitcoin_coinbase, compute_witness_root(&[]))
        .expect("Failed to build coinbase proof for test");

    let mut bitcoin_transactions = Vec::with_capacity(template_transactions.len() + 1);
    bitcoin_transactions.push(bitcoin_coinbase.clone());
    bitcoin_transactions.extend(template_transactions);

    let merkle_root = bitcoin::merkle_tree::calculate_root(
        bitcoin_transactions.iter().map(|tx| tx.compute_txid()),
    )
    .unwrap()
    .into();

    let bitcoin_header = Header {
        version: bitcoin::block::Version::from_consensus(template.version),
        prev_blockhash: BlockHash::from_str(&template.previousblockhash).unwrap(),
        merkle_root,
        time: fixture.ntime,
        bits: CompactTarget::from_unprefixed_hex(&template.bits).unwrap(),
        nonce: fixture.nonce,
    };

    let share_header = ShareHeader {
        prev_share_blockhash: BlockHash::all_zeros(),
        uncles: vec![],
        miner_bitcoin_address,
        miner_address: make_test_share_program(1).into(),
        bitcoin_header,
        time: 1700000000u32,
        bits: CompactTarget::from_consensus(0x1b4188f5),
        donation_address: None,
        donation: None,
        fee_address: None,
        fee: None,
        bitcoin_height: template.height as u64,
        coinbase_proof,
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version: crate::shares::share_version::ShareVersion::CURRENT,
        asert_bits: CompactTarget::default(),
        wanted_bits: CompactTarget::default(),
        band_cap: 0,
        payout_level: 0,
        coinbase_limit: CoinbaseLimit::NONE,
        weak_ratio: 0,
        weak_count: 0,
        weak_asking: 0,
        weak_root: crate::shares::weak::empty_weak_root(),
    };

    let template_merkle_branches = build_merkle_branches_for_template(&template)
        .unwrap()
        .into_iter()
        .map(TxMerkleNode::from_raw_hash)
        .collect();

    ShareBlock {
        header: share_header,
        transactions: vec![ShareTransaction(share_coinbase)],
        template_merkle_branches,
        bitcoin_coinbase,
        weak_shares: Vec::new(),
        pruned_weak_shares: None,
    }
}

/// The version a share chain follows before a vote moves it to the newest one
/// this build implements. While there is only version 1 this is version 0,
/// which never existed: it keeps the vote tested before the first rule that
/// needs it.
#[cfg(any(test, feature = "test-utils"))]
pub const SHARE_VERSION_BEFORE_NEWEST: u32 = MAX_SUPPORTED_SHARE_VERSION - 1;

/// What a share of a chain at the newest version this build implements
/// carries.
#[cfg(any(test, feature = "test-utils"))]
pub const NEWEST_SHARE_VERSION: ShareVersion = ShareVersion {
    version: MAX_SUPPORTED_SHARE_VERSION,
    desired_version: MAX_SUPPORTED_SHARE_VERSION,
};

#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Default)]
pub struct TestShareBlockBuilder {
    bitcoin_block: Option<Block>,
    prev_share_blockhash: Option<String>,
    uncles: Vec<BlockHash>,
    miner_pubkey: Option<String>,
    share_owner: Option<ShareOwner>,
    payout_address: Option<PayoutAddress>,
    transactions: Vec<Transaction>,
    work: Option<u32>,
    nonce: Option<u32>,
    bits: Option<CompactTarget>,
    time: Option<u32>,
    cuts: TestShareCuts,
    band: Option<TestShareBand>,
    payout_level: u8,
    coinbase_limit: CoinbaseLimit,
    weak_ratio: Option<u32>,
    weak_shares: Vec<crate::shares::weak::WeakShare>,
    weak_asking: u16,
    share_version: ShareVersion,
}

/// The header of a token share on Bitcoin Cash mainnet after its one-minute
/// switch, and the tick info of the BCH block it builds on. Its nBits are
/// what BCHN gives the block after that one.
///
/// No release pins mainnet's switch, so the pins still count ten-minute
/// blocks here and call these nBits over ten times too easy.
#[cfg(test)]
pub fn token_share_header_after_mainnet_switch() -> (ShareHeader, TickInfo) {
    //* A switch after block 1,003,000, on schedule ever since the anchor.
    let mainnet = BchAsert::MAINNET;
    let switch_height: i64 = 1_003_000;
    let height: i64 = 1_005_400;
    let bch_prev = TickInfo {
        ticks: 600 * switch_height + 60 * (height - 1 - switch_height),
        next_interval: 60,
    };
    let prev_time =
        mainnet.anchor_parent_time + bch_prev.ticks - 600 * i64::from(mainnet.anchor_height);

    let mut header = TestShareBlockBuilder::new().build().header;
    header.bitcoin_header.prev_blockhash = BlockHash::from_byte_array([0x5c; 32]);
    header.bitcoin_header.bits = mainnet.next_bits(bch_prev, prev_time as u32).unwrap();
    header.bitcoin_header.time = prev_time as u32 + 60;
    header.bitcoin_height = height as u64;
    header.bch_coinbase = Some(BchCoinbase {
        prefix: Builder::new().push_int(height).into_bytes(),
        merge_mining: MergeMiningCommitment {
            root: [0x01; 32],
            height: 0,
            salt: 0,
        },
    });
    (header, bch_prev)
}

/// The donation and fee a test share commits, in its header and in the
/// share commitment its coinbase carries, as a mined share does.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Default)]
struct TestShareCuts {
    donation_address: Option<PayoutAddress>,
    donation: Option<u16>,
    fee_address: Option<PayoutAddress>,
    fee: Option<u16>,
}

/// The difficulty band a test share commits (`shares::band`): its minimum,
/// the target its node wanted and its band cap.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Debug, Clone, Copy)]
struct TestShareBand {
    asert_bits: CompactTarget,
    wanted_bits: CompactTarget,
    band_cap: u32,
}

#[cfg(any(test, feature = "test-utils"))]
impl TestShareBand {
    /// The band a share owned by `share_owner` at `share_bits` carries when
    /// the test sets none: a Bitcoin Cash share at its minimum in a band of
    /// one, and no band on Bitcoin.
    fn default_for(share_owner: &ShareOwner, share_bits: CompactTarget) -> Self {
        match share_owner {
            ShareOwner::CashP2pkh(_) => Self {
                asert_bits: share_bits,
                wanted_bits: share_bits,
                band_cap: crate::shares::band::BAND_CAP_UNIT,
            },
            _ => Self {
                asert_bits: CompactTarget::default(),
                wanted_bits: CompactTarget::default(),
                band_cap: 0,
            },
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl TestShareBlockBuilder {
    pub fn new() -> Self {
        Self {
            payout_level: MIN_PAYOUT_LEVEL,
            ..Self::default()
        }
    }

    pub fn bitcoin_header(mut self, bitcoin_block: Block) -> Self {
        self.bitcoin_block = Some(bitcoin_block);
        self
    }

    pub fn prev_share_blockhash(mut self, prev_share_blockhash: String) -> Self {
        self.prev_share_blockhash = Some(prev_share_blockhash);
        self
    }

    pub fn uncles(mut self, uncles: Vec<BlockHash>) -> Self {
        self.uncles = uncles;
        self
    }

    pub fn miner_pubkey(mut self, pubkey_hex: &str) -> Self {
        self.miner_pubkey = Some(pubkey_hex.to_string());
        self
    }

    pub fn nonce(mut self, nonce: u32) -> Self {
        self.nonce = Some(nonce);
        self
    }

    /// Use this share owner instead of the taproot owner derived from the
    /// miner pubkey, e.g. a Bitcoin Cash P2PKH owner.
    pub fn share_owner(mut self, share_owner: ShareOwner) -> Self {
        self.share_owner = Some(share_owner);
        self
    }

    /// Pay the share's coinbase slice to `address` instead of the signet
    /// P2WPKH address derived from the miner pubkey, e.g. a Bitcoin Cash
    /// P2PKH payout.
    pub fn payout_address(mut self, address: PayoutAddress) -> Self {
        self.payout_address = Some(address);
        self
    }

    pub fn add_transaction(mut self, transaction: Transaction) -> Self {
        self.transactions.push(transaction);
        self
    }

    pub fn work(mut self, work: u32) -> Self {
        self.work = Some(work);
        self
    }

    pub fn bits(mut self, bits: CompactTarget) -> Self {
        self.bits = Some(bits);
        self
    }

    pub fn time(mut self, time: u32) -> Self {
        self.time = Some(time);
        self
    }

    /// Commit a donation of `basis_points` to `address`, as a share mined
    /// with that donation does.
    pub fn donation(mut self, address: PayoutAddress, basis_points: u16) -> Self {
        self.cuts.donation_address = Some(address);
        self.cuts.donation = Some(basis_points);
        self
    }

    /// Commit a fee of `basis_points` to `address`, as a share mined on a
    /// node taking that fee does.
    pub fn fee(mut self, address: PayoutAddress, basis_points: u16) -> Self {
        self.cuts.fee_address = Some(address);
        self.cuts.fee = Some(basis_points);
        self
    }

    pub fn with_easy_target(self) -> Self {
        let easy_target = bitcoin::CompactTarget::from_consensus(0x2100ffff);
        self.bits(easy_target)
    }

    /// Commit this difficulty band (`shares::band`) instead of the default,
    /// which puts a Bitcoin Cash share at its minimum in a band of one: a
    /// share mined heavier, or one claiming another minimum or cap.
    pub fn band(
        mut self,
        asert_bits: CompactTarget,
        wanted_bits: CompactTarget,
        band_cap: u32,
    ) -> Self {
        self.band = Some(TestShareBand {
            asert_bits,
            wanted_bits,
            band_cap,
        });
        self
    }

    /// Commit payout level `payout_level` (`accounting::payout::payout_levels`)
    /// instead of the lowest a Bitcoin Cash share may carry. A Bitcoin share
    /// carries no level.
    pub fn payout_level(mut self, payout_level: u8) -> Self {
        self.payout_level = payout_level;
        self
    }

    /// Commit this limit on the coinbase (`shares::coinbase_limit`) instead of
    /// none. Only a Bitcoin Cash share carries one.
    pub fn coinbase_limit(mut self, coinbase_limit: CoinbaseLimit) -> Self {
        self.coinbase_limit = coinbase_limit;
        self
    }

    /// Commit this weak ratio (`shares::weak`) instead of the default, the
    /// genesis ratio `R_MAX` on Bitcoin Cash, which stays where it is under a
    /// parent carrying no weak shares.
    pub fn weak_ratio(mut self, weak_ratio: u32) -> Self {
        self.weak_ratio = Some(weak_ratio);
        self
    }

    /// Carry these weak shares in the body, and commit their count and root
    /// in the header, as a share built on a job carrying them does.
    pub fn weak_shares(mut self, weak_shares: Vec<crate::shares::weak::WeakShare>) -> Self {
        self.weak_shares = weak_shares;
        self
    }

    /// Commit this many of the carried weak shares as asking for an easier
    /// weak target (`ShareHeader::weak_asking`) instead of none.
    pub fn weak_asking(mut self, weak_asking: u16) -> Self {
        self.weak_asking = weak_asking;
        self
    }

    /// Follow and desire these share versions (`shares::share_version`)
    /// instead of this build's, `ShareVersion::CURRENT`.
    pub fn share_version(mut self, share_version: ShareVersion) -> Self {
        self.share_version = share_version;
        self
    }

    pub fn build(self) -> ShareBlock {
        let default_pubkey_hex =
            "020202020202020202020202020202020202020202020202020202020202020202";
        let pubkey_hex = self.miner_pubkey.as_deref().unwrap_or(default_pubkey_hex);
        let pubkey = CompressedPublicKey::from_str(pubkey_hex).unwrap();
        let btcaddress = self
            .payout_address
            .unwrap_or_else(|| Address::p2wpkh(&pubkey, bitcoin::Network::Signet).into());
        let secp = Secp256k1::verification_only();
        let share_owner = self.share_owner.unwrap_or_else(|| {
            P2PoolAddress::from_internal_key(
                pubkey.0.x_only_public_key().0,
                None,
                bitcoin::Network::Signet,
                &secp,
            )
            .unwrap()
            .witness_program()
            .into()
        });

        // The share coinbase is built inside test_share_block, not here: it
        // carries the weak block hash, so it cannot exist until the bitcoin
        // header does. Hand over the non-coinbase transactions only.
        let other_share_transactions: Vec<ShareTransaction> = self
            .transactions
            .into_iter()
            .map(ShareTransaction)
            .collect();
        test_share_block(
            self.bitcoin_block,
            self.prev_share_blockhash
                .unwrap_or(BlockHash::all_zeros().to_string())
                .as_str(),
            self.uncles,
            &btcaddress,
            &share_owner,
            other_share_transactions,
            self.work,
            self.nonce,
            self.bits,
            self.time,
            self.cuts,
            self.band,
            (self.payout_level, self.coinbase_limit),
            TestShareWeak {
                weak_ratio: self.weak_ratio,
                weak_shares: self.weak_shares,
                weak_asking: self.weak_asking,
            },
            self.share_version,
        )
    }
}

/// A Bitcoin Cash weak share mined on `parent`, known by the proof-of-work
/// hash `nonce` gives it, for tests that need only its identity and parent:
/// its coinbase fields are placeholders no check would pass.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_weak_share_on(parent: BlockHash, nonce: u32) -> crate::shares::weak::WeakShare {
    crate::shares::weak::WeakShare {
        header: TestShareBlockBuilder::new()
            .share_owner(ShareOwner::CashP2pkh([0x33; 20]))
            .prev_share_blockhash(parent.to_string())
            .nonce(nonce)
            .build()
            .header,
        coinbase_script_sig: bitcoin::ScriptBuf::new(),
        coinbase_value: 1,
        merkle_branch: Vec::new(),
    }
}

/// The weak shares a test share carries, how many of them it commits as
/// asking and the weak ratio it commits.
#[cfg(any(test, feature = "test-utils"))]
struct TestShareWeak {
    weak_ratio: Option<u32>,
    weak_shares: Vec<crate::shares::weak::WeakShare>,
    weak_asking: u16,
}

#[cfg(any(test, feature = "test-utils"))]
impl TestShareWeak {
    /// The weak ratio, count, number asking and root a share owned by
    /// `share_owner` commits: the set ratio or `R_MAX`, and its carried weak
    /// shares, on Bitcoin Cash; zero on Bitcoin, which carries none. A
    /// parent at `R_MAX` carrying no weak shares keeps its ratio
    /// (`shares::weak::next_weak_ratio`), so a test chain of such shares
    /// keeps the weak ratio rule without setting it.
    fn commitment_fields(&self, share_owner: &ShareOwner) -> (u32, u16, u16, sha256d::Hash) {
        match share_owner {
            ShareOwner::CashP2pkh(_) => (
                self.weak_ratio
                    .unwrap_or(crate::shares::weak::WEAK_RATIO_MAX),
                self.weak_shares.len() as u16,
                self.weak_asking,
                crate::shares::weak::weak_root(&self.weak_shares),
            ),
            _ => (0, 0, 0, crate::shares::weak::empty_weak_root()),
        }
    }
}

/// Load share headers test data from the JSON fixture file.
#[cfg(test)]
pub fn load_share_headers_test_data() -> serde_json::Value {
    let json_string =
        std::fs::read_to_string("../p2poolv2_tests/test_data/validation/share_headers.json")
            .expect("Failed to read share_headers.json");
    serde_json::from_str(&json_string).unwrap()
}

/// Wrap headers in a `ShareHeaderBatch` where every header has an empty
/// coinbase merkle branch: the branch of a block template holding only the
/// coinbase, as every `TestShareBlockBuilder` block is.
#[cfg(test)]
pub fn share_header_batch_with_empty_branches(
    headers: Vec<ShareHeader>,
) -> crate::node::messages::ShareHeaderBatch {
    crate::node::messages::ShareHeaderBatch::from_headers_with_branches(
        headers
            .into_iter()
            .map(|header| (header, Vec::new()))
            .collect(),
    )
}

/// Build a ShareBlock from a header with empty transactions.
#[cfg(test)]
pub fn empty_share_block_from_header(header: ShareHeader) -> ShareBlock {
    ShareBlock {
        header,
        transactions: Vec::new(),
        template_merkle_branches: vec![],
        bitcoin_coinbase: empty_bitcoin_coinbase(),
        weak_shares: Vec::new(),
        pruned_weak_shares: None,
    }
}

/// Build a ShareBlock with valid PoW from the fixture "valid_header".
#[cfg(test)]
pub fn valid_share_block_from_fixture() -> ShareBlock {
    let test_data = load_share_headers_test_data();
    let header: ShareHeader = serde_json::from_value(test_data["valid_header"].clone()).unwrap();
    ShareBlock {
        header,
        transactions: Vec::new(),
        template_merkle_branches: vec![],
        bitcoin_coinbase: empty_bitcoin_coinbase(),
        weak_shares: Vec::new(),
        pruned_weak_shares: None,
    }
}

#[cfg(test)]
pub fn multiplied_compact_target_as_work(bits: u32, multiplier: u32) -> bitcoin::Work {
    bitcoin::Target::from_compact(CompactTarget::from_consensus(bits * multiplier)).to_work()
}

#[cfg(any(test, feature = "test-utils"))]
#[allow(clippy::too_many_arguments)] // wiring constructor: each parameter is a distinct collaborator, a params struct would only move the list
fn test_share_block(
    bitcoin_block: Option<Block>,
    prev_share_blockhash: &str,
    uncles: Vec<BlockHash>,
    btcaddress: &PayoutAddress,
    share_owner: &ShareOwner,
    other_share_transactions: Vec<ShareTransaction>,
    work: Option<u32>,
    nonce: Option<u32>,
    bits: Option<CompactTarget>,
    time: Option<u32>,
    cuts: TestShareCuts,
    band: Option<TestShareBand>,
    payout_terms: (u8, CoinbaseLimit),
    weak: TestShareWeak,
    share_version: ShareVersion,
) -> ShareBlock {
    //* A Bitcoin share carries no payout level and no coinbase limit.
    let (payout_level, coinbase_limit) = match share_owner {
        ShareOwner::CashP2pkh(_) => payout_terms,
        _ => (0, CoinbaseLimit::NONE),
    };
    let share_bits = bits.unwrap_or(CompactTarget::from_consensus(
        0x01e0377ae * work.unwrap_or(1),
    ));
    let share_band = band.unwrap_or_else(|| TestShareBand::default_for(share_owner, share_bits));
    let (weak_ratio, weak_count, weak_asking, weak_root) = weak.commitment_fields(share_owner);
    let share_time = time.unwrap_or(1700000000u32);
    let prev_blockhash = BlockHash::from_str(prev_share_blockhash).unwrap();

    let (bitcoin_header, coinbase_proof, bitcoin_coinbase) = match bitcoin_block {
        // A caller-supplied bitcoin block has no share commitment in its
        // coinbase, so there is nothing for a proof to show.
        Some(block) => {
            let bitcoin_coinbase = block
                .txdata
                .first()
                .cloned()
                .unwrap_or_else(empty_bitcoin_coinbase);
            (block.header, CoinbaseProof::default(), bitcoin_coinbase)
        }
        None => {
            // Build a commitment matching the share header fields. Both the
            // owner and the share witness root are taken from what this block
            // actually carries: they are digested now, so a builder that
            // hardcoded either would produce blocks that fail
            // validate_bitcoin_coinbase for a reason unrelated to the test.
            let commitment = ShareCommitment {
                prev_share_blockhash: prev_blockhash,
                uncles: uncles.clone(),
                miner_bitcoin_address: btcaddress.clone(),
                miner_address: *share_owner,
                share_witness_root: compute_witness_root(&other_share_transactions),
                bits: share_bits,
                time: share_time,
                donation_address: cuts.donation_address.clone(),
                donation: cuts.donation,
                fee_address: cuts.fee_address.clone(),
                fee: cuts.fee,
                bch_coinbase: None,
                pool_merge_mining: None,
                share_version,
                asert_bits: share_band.asert_bits,
                wanted_bits: share_band.wanted_bits,
                band_cap: share_band.band_cap,
                payout_level,
                coinbase_limit,
                weak_ratio,
                weak_count,
                weak_asking,
                weak_root,
            };

            let bitcoin_coinbase = build_bitcoin_coinbase_transaction(
                bitcoin::transaction::Version::TWO,
                &[OutputPair {
                    address: btcaddress.clone(),
                    amount: bitcoin::Amount::from_sat(5_000_000_000),
                }],
                1,
                PushBytesBuf::from(&[0u8]),
                None,
                b"P2Poolv2",
                Some(commitment.hash()),
                TEST_COINBASE_NSECS,
                None,
            )
            .expect("Failed to build bitcoin coinbase for test");
            let coinbase_proof = CoinbaseProof::from_coinbase(
                &bitcoin_coinbase,
                compute_witness_root(&other_share_transactions),
            )
            .expect("Failed to build coinbase proof for test");

            let template_merkle_root = bitcoin::merkle_tree::calculate_root(
                [bitcoin_coinbase.clone()]
                    .iter()
                    .map(|tx| tx.compute_txid()),
            )
            .unwrap()
            .into();

            (
                Header {
                    version: bitcoin::block::Version::TWO,
                    prev_blockhash: BlockHash::all_zeros(),
                    merkle_root: template_merkle_root,
                    time: 0x01e0377ae,
                    bits: share_bits,
                    nonce: nonce.unwrap_or(0xe9695791),
                },
                coinbase_proof,
                bitcoin_coinbase,
            )
        }
    };

    // The coinbase can only be built now, once the bitcoin header exists,
    // and the share merkle root only after that.
    let share_coinbase = build_sharechain_coinbase_transaction(
        share_owner,
        bitcoin_header.block_hash(),
        &other_share_transactions,
    );
    let mut transactions = Vec::with_capacity(1 + other_share_transactions.len());
    transactions.push(ShareTransaction(share_coinbase));
    transactions.extend(other_share_transactions);

    let header = ShareHeader {
        prev_share_blockhash: prev_blockhash,
        uncles,
        miner_bitcoin_address: btcaddress.clone(),
        miner_address: *share_owner,
        bitcoin_header,
        time: share_time,
        bits: share_bits,
        donation_address: cuts.donation_address,
        donation: cuts.donation,
        fee_address: cuts.fee_address,
        fee: cuts.fee,
        bitcoin_height: 1,
        coinbase_proof,
        bch_coinbase: None,
        pool_merge_mining: None,
        share_version,
        asert_bits: share_band.asert_bits,
        wanted_bits: share_band.wanted_bits,
        band_cap: share_band.band_cap,
        payout_level,
        coinbase_limit,
        weak_ratio,
        weak_count,
        weak_asking,
        weak_root,
    };

    ShareBlock {
        header,
        transactions,
        template_merkle_branches: vec![],
        bitcoin_coinbase,
        weak_shares: weak.weak_shares,
        pruned_weak_shares: None,
    }
}

/// Builder for creating test ShareHeader instances
#[cfg(test)]
#[derive(Default)]
pub struct TestShareHeaderBuilder {
    prev_share_blockhash: Option<BlockHash>,
    uncles: Vec<BlockHash>,
    btcaddress: Option<PayoutAddress>,
    transactions: Vec<Transaction>,
}

#[cfg(test)]
impl TestShareHeaderBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn prev_share_blockhash(mut self, prev_share_blockhash: BlockHash) -> Self {
        self.prev_share_blockhash = Some(prev_share_blockhash);
        self
    }

    pub fn uncles(mut self, uncles: Vec<BlockHash>) -> Self {
        self.uncles = uncles;
        self
    }

    pub fn add_uncle(mut self, uncle: BlockHash) -> Self {
        self.uncles.push(uncle);
        self
    }

    pub fn btcaddress(mut self, btcaddress: PayoutAddress) -> Self {
        self.btcaddress = Some(btcaddress);
        self
    }

    pub fn transactions(mut self, transactions: Vec<Transaction>) -> Self {
        self.transactions = transactions;
        self
    }

    pub fn build(self) -> ShareHeader {
        let default_address = make_test_address(1);
        let share_address = make_test_share_program(1);

        let default_merkle_root = {
            let tx = test_coinbase_transaction(1);
            bitcoin::merkle_tree::calculate_root(std::iter::once(tx.compute_txid()))
                .unwrap()
                .into()
        };

        ShareHeader {
            prev_share_blockhash: self.prev_share_blockhash.unwrap_or(BlockHash::all_zeros()),
            uncles: self.uncles,
            miner_bitcoin_address: self.btcaddress.unwrap_or(default_address),
            miner_address: share_address.into(),
            bitcoin_header: Header {
                version: bitcoin::block::Version::TWO,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: default_merkle_root,
                time: 1700000000u32,
                bits: CompactTarget::from_consensus(0x1b4188f5),
                nonce: 0,
            },
            time: 1700000000u32,
            bits: CompactTarget::from_consensus(0x1b4188f5),
            donation_address: None,
            donation: None,
            fee_address: None,
            fee: None,
            bitcoin_height: 1,
            coinbase_proof: CoinbaseProof::default(),
            bch_coinbase: None,
            pool_merge_mining: None,
            share_version: crate::shares::share_version::ShareVersion::CURRENT,
            asert_bits: CompactTarget::default(),
            wanted_bits: CompactTarget::default(),
            band_cap: 0,
            payout_level: 0,
            coinbase_limit: CoinbaseLimit::NONE,
            weak_ratio: 0,
            weak_count: 0,
            weak_asking: 0,
            weak_root: crate::shares::weak::empty_weak_root(),
        }
    }
}

// Bitcoin Cash share-transfer fixtures, signed offline by BCHN 29.2.0
// `bitcoin-tx -regtest` with one key over two P2PKH prevouts (0.0005 and
// 0.0007 BCH): input 0 spends 1111...:0 and input 1 spends 2222...:3 with
// sequence 0xfffffffe; the outputs pay 0.0006 BCH back to the key and
// 0.00005 BCH to OP_RETURN. `-signschnorr` picked the algorithm and
// `sign=` the sighash flags.
pub const BCH_TRANSFER_SCRIPT_PUBKEY: &str = "76a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac";
pub const BCH_TRANSFER_UNCOMPRESSED_SCRIPT_PUBKEY: &str =
    "76a914dd51b25d7d8555950a798d7d8b43ca4e91d809d788ac";
pub const BCH_TRANSFER_SCHNORR_ALL: &str = "02000000021111111111111111111111111111111111111111111111111111111111111111000000006441a7db708a74008fe9d8648cebd1dddc5228e223740a9d5111ea3d6b64e40f37516eb0c0ae302e2d8a7da875c1bce28ae1a99a7d0ee1388c010f62660575977b294121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff22222222222222222222222222222222222222222222222222222222222222220300000064412bb20123b4c8dc8a47287e101eff575e794032ad523f82161280c45980ec8c741ce7fada51c1a5aa18b5617753bcbff82383ffcda9162ff8f8f2ff7562dca5014121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";
pub const BCH_TRANSFER_ECDSA_ALL: &str = "02000000021111111111111111111111111111111111111111111111111111111111111111000000006a473044022018e8ab413053a477071eef973bb34ff98f000dd2f95c5abd7fbe5dda070b3b650220325cc7dfd298c5ab0347021fe81031a758fceff3299be8bf3c5d1ae7051e1ccc4121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff2222222222222222222222222222222222222222222222222222222222222222030000006a47304402204ff01a81fd940b1306cd190af1259a0a6a32c81ebabd6e4f2c3eca13aeae40250220749bfcdcd0241f451e18fb8cbbf0041c997871029375646e4570340f8721a7de4121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";
pub const BCH_TRANSFER_ECDSA_NONE: &str = "02000000021111111111111111111111111111111111111111111111111111111111111111000000006a473044022057a0ab386933ce006dad50f9a61cea75315fb814209d9a9bf38b5d6ae080c8e702204f772c32edd5db0bf75fbcbcf502af91dd698924fcbbde8422fe3e5e4438776e4221036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff2222222222222222222222222222222222222222222222222222222222222222030000006a47304402204fd375682769d1d7eba1b9928c9893d137793daa5e969080f53fd10559f8d54702202c2f8a84b6288989c1364b8b5fb57d1af4c7ae2022a5ff650fa816a532eb26c44221036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";
pub const BCH_TRANSFER_SCHNORR_SINGLE: &str = "020000000211111111111111111111111111111111111111111111111111111111111111110000000064414c3dded8448f9912dd5096ff7a49f6db55943b90459b3794a84f2d3d201c4655987cbbc2c02ffb65f41c41d113acbc34cf4e3b0844195461547abd3cd8fc3c684321036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff2222222222222222222222222222222222222222222222222222222222222222030000006441bd96640b54aee4b000a9767ec44c3fc42a16cf6ef90ae9dadf455b7030e52e7f6c385ed8e8a19c03af48e0ddc085d3c7ea6693e75b3c81251546a7c5306eeaff4321036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";
pub const BCH_TRANSFER_SCHNORR_ALL_ANYONE_CAN_PAY: &str = "0200000002111111111111111111111111111111111111111111111111111111111111111100000000644116f79dd7e52c183fbf37136d0a9baec22b915470b500faa240c699af355d14ef9fe03f6fa83c2e0303aa52bcf23dea93fc3487d7385a1f256f09781fe49d22bec121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff22222222222222222222222222222222222222222222222222222222222222220300000064414efa2637e15d9e6ba98bce5af2e89b90a84ac83024361e15be64eba6f60d63f6483d045f92fefc3493ad75ddef41005086ae9e994c32100d033789bd19abcf0ec121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";
pub const BCH_TRANSFER_ECDSA_ALL_UNCOMPRESSED: &str = "02000000021111111111111111111111111111111111111111111111111111111111111111000000008a473044022066a79aa34efe00584fe13319e68a2603b5b4515b1ec2d487501a0c5d2c6ccf64022062f4b2705fcc4a6559ec55014a557de89affd28d3bf2873f61177bfb4db5e24d4141046abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d173739060b128a9b4ede8c494a88d554185050346e2c84b04ff981f6fec341ac2be26975ffffffff2222222222222222222222222222222222222222222222222222222222222222030000008a473044022012df0d62b17324dbac449f4ccf42245516618df5622eda534959d0f40b6b9770022067edab590f53ac818f3b2c404b97e38da7c9433feb418e943c8390ca206547274141046abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d173739060b128a9b4ede8c494a88d554185050346e2c84b04ff981f6fec341ac2be26975feffffff0260ea0000000000001976a914dd51b25d7d8555950a798d7d8b43ca4e91d809d788ac8813000000000000016a00000000";
pub const BCH_TRANSFER_SCHNORR_ALL_UNCOMPRESSED: &str = "0200000002111111111111111111111111111111111111111111111111111111111111111100000000844162e08427e8d97160b476e4f2ee0a9f6fb2b675addabea4c4befa923fb81a606db0d99d342a0906efe6928c04f654ef01e11f0caad52c34323e08f57451d8fe684141046abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d173739060b128a9b4ede8c494a88d554185050346e2c84b04ff981f6fec341ac2be26975ffffffff22222222222222222222222222222222222222222222222222222222222222220300000084412e1d0273dbbde057a37537be3b250e3df71d539199782f8f05d1302874d5a5476a4845df7ac89b5fd166ad590b50b888a5db50f13a305b8348f4368a2688f6fd4141046abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d173739060b128a9b4ede8c494a88d554185050346e2c84b04ff981f6fec341ac2be26975feffffff0260ea0000000000001976a914dd51b25d7d8555950a798d7d8b43ca4e91d809d788ac8813000000000000016a00000000";
/// Same transaction signed with plain SIGHASH_ALL, as a Bitcoin wallet would.
pub const BCH_TRANSFER_ECDSA_ALL_WITHOUT_FORK_ID: &str = "02000000021111111111111111111111111111111111111111111111111111111111111111000000006a473044022079405c5f28850faaaaba9334004ed4bdda2acf6eaa0d1ab299eb4cf1436e960c022032061ddfa3a47ef57623afda44eaed3cab0b18b35fa144e09610433463b43ce90121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906ffffffff2222222222222222222222222222222222222222222222222222222222222222030000006a47304402203cb29b30ad15f9df714e36f912400a167f790fdd1b46294bf26d0c6412aa2b06022040e76dc10848070ab48ef64f88ab4b3f90e8d2f9a96bccf5df77fb7bdebcb26c0121036abbb610b315c17ddc6ab3f855f02bc6ac95690dee2b1ff88da99b6d17373906feffffff0260ea0000000000001976a9147b00ca78ec9935f4794bf1b1af2c08f2e33dfc7488ac8813000000000000016a00000000";

// Share-trading fixtures. Fixed private keys for the two sides of a trade,
// spelled out here so tests sign real Bitcoin Cash transactions without any
// code that generates keys, and the seller's 32-byte secret.
/// Private key of the seller, who mines the shares and holds the secret.
pub const TRADE_SELLER_SECRET_KEY: [u8; 32] = [0x5e; 32];
/// Private key of the buyer, who pays BCH for the shares.
pub const TRADE_BUYER_SECRET_KEY: [u8; 32] = [0xb7; 32];
/// The secret whose SHA256 locks both legs of a trade.
pub const TRADE_SECRET: [u8; 32] = [0x42; 32];

/// The seller's `shares` given to the buyer with a line for `chain` that the
/// seller signs as a wallet does.
#[cfg(test)]
pub fn give_with_a_signed_line(shares: &[ShareCoin], chain: &LineChain) -> Transaction {
    let key = |secret| TradeKey::new(PrivateKey::from_slice(secret, NetworkKind::Test).unwrap());
    let gift = MessageAction::Give {
        to: key(&TRADE_BUYER_SECRET_KEY).pubkey_hash(),
    };
    let unsigned = UnsignedMessageSpend::new(gift, shares, Amount::ZERO).unwrap();
    let line = unsigned.line(chain);
    unsigned.signed(&key(&TRADE_SELLER_SECRET_KEY).sign_message(&line).unwrap())
}

/// What tracing writes while a test holds the guard of [`TestLog::capture`],
/// for tests that read the log. The capture covers the test's own thread,
/// which runs every task of a `#[tokio::test]`.
#[cfg(any(test, feature = "test-utils"))]
#[derive(Clone, Default)]
pub struct TestLog(Arc<Mutex<Vec<u8>>>);

#[cfg(any(test, feature = "test-utils"))]
impl TestLog {
    /// Capture what this thread logs until the returned guard drops.
    pub fn capture() -> (Self, DefaultGuard) {
        let log = Self::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (log, tracing::subscriber::set_default(subscriber))
    }

    /// Everything logged so far.
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl std::io::Write for TestLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A Bitcoin Cash script machine run opcode by opcode over the actual bytes;
/// see the module documentation.
#[cfg(test)]
pub mod bch_vm;
