// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The miner's side of a Stratum V2 connection: plain frames to a pool on
//! the same computer, or the Noise NX handshake and encrypted frames when
//! the miner pins the pool's authority key.
//!
//! The connection is split in two halves so the session can wait for the
//! pool's next frame and send a share at the same time.

use crate::{ToolError, ToolResult};
use binary_sv2::{GetSize, Serialize};
use codec_sv2::{
    Decoded, Decoder, Decrypted, Encoder, Handshake, NoiseDecoder, NoiseEncoder,
    TransportDecryptState, TransportEncryptState,
};
use framing_sv2::framing::{MessageFrame, SerializedFrame};
use noise_sv2::{INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE, Initiator};
use std::collections::VecDeque;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::timeout;

/// One message from the pool: its extension type without the channel bit,
/// its message type and its payload.
#[derive(Debug)]
pub(crate) struct Frame {
    pub(crate) extension_type: u16,
    pub(crate) message_type: u8,
    pub(crate) payload: Vec<u8>,
}

/// Encode `message` as one plain frame of the base protocol, with the
/// channel bit when `channel_message` is set.
pub(crate) fn encode<T: Serialize + GetSize>(
    message: T,
    message_type: u8,
    channel_message: bool,
) -> ToolResult<Vec<u8>> {
    let frame = MessageFrame::from_message(message, message_type, 0, channel_message)
        .map_err(|error| ToolError::message(format!("cannot frame message: {error:?}")))?;
    Encoder::new()
        .encode(frame)
        .map_err(|error| ToolError::message(format!("cannot encode message: {error:?}")))
}

/// Connect to `address` and, with `authority_public_key`, run the Noise
/// handshake and accept only a certificate that key signed.
pub(crate) async fn connect(
    address: &str,
    authority_public_key: Option<[u8; 32]>,
    connect_timeout: Duration,
) -> ToolResult<(Reader, Writer)> {
    let mut stream = timeout(connect_timeout, TcpStream::connect(address))
        .await
        .map_err(|_| ToolError::message(format!("connecting to {address} timed out")))?
        .map_err(|source| ToolError::Io {
            context: format!("cannot connect to {address}"),
            source,
        })?;
    stream.set_nodelay(true).ok();
    let noise = match authority_public_key {
        Some(key) => Some(handshake(&mut stream, key, connect_timeout).await?),
        None => None,
    };
    Ok(split(stream, noise))
}

/// The two halves of a connection whose handshake, if any, is done.
pub(crate) fn split(
    stream: TcpStream,
    noise: Option<(NoiseEncoder, TransportEncryptState, TransportDecryptState)>,
) -> (Reader, Writer) {
    let (read_half, write_half) = stream.into_split();
    let (decoding, encrypt) = match noise {
        Some((encoder, encrypt, decrypt)) => (
            Decoding::Noise {
                decoder: NoiseDecoder::new(),
                decrypt: Some(decrypt),
            },
            Some((encoder, encrypt)),
        ),
        None => (Decoding::Plain(Decoder::new()), None),
    };
    (
        Reader {
            half: read_half,
            decoding,
            inbox: Vec::with_capacity(4096),
            ready: VecDeque::new(),
        },
        Writer {
            half: write_half,
            encrypt,
        },
    )
}

/// The initiator side of the Noise NX handshake.
async fn handshake(
    stream: &mut TcpStream,
    authority_public_key: [u8; 32],
    reply_timeout: Duration,
) -> ToolResult<(NoiseEncoder, TransportEncryptState, TransportDecryptState)> {
    let initiator = Initiator::from_raw_k(authority_public_key)
        .map_err(|error| ToolError::message(format!("invalid authority key: {error:?}")))?;
    let (hello, waiting) = Handshake::initiator(initiator)
        .step_0()
        .map_err(|error| ToolError::message(format!("handshake failed: {error:?}")))?;
    let mut encoder = NoiseEncoder::new();
    stream
        .write_all(encoder.encode_handshake(hello).as_ref())
        .await
        .map_err(|source| ToolError::Io {
            context: "cannot send the handshake".to_string(),
            source,
        })?;
    let mut reply = [0u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE];
    timeout(reply_timeout, stream.read_exact(&mut reply))
        .await
        .map_err(|_| ToolError::message("the pool did not answer the handshake"))?
        .map_err(|source| ToolError::Io {
            context: "cannot read the handshake reply".to_string(),
            source,
        })?;
    let transport = waiting.step_2(reply).map_err(|error| {
        ToolError::message(format!(
            "the pool's certificate is not signed by the pinned authority key: {error:?}"
        ))
    })?;
    let (encrypt, decrypt) = transport.split();
    Ok((encoder, encrypt, decrypt))
}

enum Decoding {
    Plain(Decoder),
    Noise {
        decoder: NoiseDecoder,
        /// Taken while a frame is decrypted, then put back.
        decrypt: Option<TransportDecryptState>,
    },
}

/// The receiving half of the connection.
pub(crate) struct Reader {
    half: OwnedReadHalf,
    decoding: Decoding,
    inbox: Vec<u8>,
    ready: VecDeque<Frame>,
}

impl Reader {
    /// The pool's next message. Cancel safe: the only await is the socket
    /// read, and bytes it returns are decoded before the next await.
    pub(crate) async fn next(&mut self) -> ToolResult<Frame> {
        let mut buffer = [0u8; 8192];
        loop {
            if let Some(frame) = self.ready.pop_front() {
                return Ok(frame);
            }
            let read = self
                .half
                .read(&mut buffer)
                .await
                .map_err(|source| ToolError::Io {
                    context: "cannot read from the pool".to_string(),
                    source,
                })?;
            if read == 0 {
                return Err(ToolError::message("the pool closed the connection"));
            }
            self.decode(&buffer[..read])?;
        }
    }

    /// Decode `incoming` into the queue of complete frames.
    fn decode(&mut self, incoming: &[u8]) -> ToolResult<()> {
        self.inbox.extend_from_slice(incoming);
        match &mut self.decoding {
            Decoding::Plain(decoder) => loop {
                match decoder
                    .next_frame()
                    .map_err(|error| ToolError::message(format!("bad frame: {error:?}")))?
                {
                    Decoded::Frame(mut frame) => {
                        let header = frame.header();
                        self.ready.push_back(Frame {
                            extension_type: header.ext_type_without_channel_msg(),
                            message_type: header.msg_type(),
                            payload: frame.payload().to_vec(),
                        });
                    }
                    Decoded::Incomplete => {
                        let room = decoder.read_len().min(self.inbox.len());
                        if room == 0 {
                            return Ok(());
                        }
                        decoder.read_buf()[..room].copy_from_slice(&self.inbox[..room]);
                        decoder
                            .advance(room)
                            .map_err(|error| ToolError::message(format!("bad frame: {error:?}")))?;
                        self.inbox.drain(..room);
                    }
                }
            },
            Decoding::Noise { decoder, decrypt } => loop {
                let state = decrypt
                    .take()
                    .ok_or_else(|| ToolError::message("decryption state lost"))?;
                match decoder
                    .next_transport_frame(state)
                    .map_err(|error| ToolError::message(format!("bad frame: {error:?}")))?
                {
                    Decrypted::Frame(mut frame, state) => {
                        *decrypt = Some(state);
                        let header = frame.header();
                        self.ready.push_back(Frame {
                            extension_type: header.ext_type_without_channel_msg(),
                            message_type: header.msg_type(),
                            payload: frame.payload().to_vec(),
                        });
                    }
                    Decrypted::Incomplete(state) => {
                        *decrypt = Some(state);
                        let room = decoder.read_len().min(self.inbox.len());
                        if room == 0 {
                            return Ok(());
                        }
                        decoder.read_buf()[..room].copy_from_slice(&self.inbox[..room]);
                        decoder
                            .advance(room)
                            .map_err(|error| ToolError::message(format!("bad frame: {error:?}")))?;
                        self.inbox.drain(..room);
                    }
                }
            },
        }
    }
}

/// The sending half of the connection.
pub(crate) struct Writer {
    half: OwnedWriteHalf,
    encrypt: Option<(NoiseEncoder, TransportEncryptState)>,
}

impl Writer {
    /// Send one plain frame, encrypted first over Noise.
    pub(crate) async fn send(&mut self, frame: Vec<u8>) -> ToolResult<()> {
        let wire = match self.encrypt.as_mut() {
            Some((encoder, state)) => {
                let serialized = SerializedFrame::<Vec<u8>>::from_bytes(frame)
                    .map_err(|_| ToolError::message("outgoing frame is incomplete"))?;
                encoder
                    .encode_transport(serialized, state)
                    .map_err(|error| ToolError::message(format!("cannot encrypt: {error:?}")))?
            }
            None => frame,
        };
        self.half
            .write_all(&wire)
            .await
            .map_err(|source| ToolError::Io {
                context: "cannot write to the pool".to_string(),
                source,
            })
    }
}
