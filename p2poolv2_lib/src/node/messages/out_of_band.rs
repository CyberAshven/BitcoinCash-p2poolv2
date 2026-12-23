// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What pool nodes say to each other about out-of-band payloads
//! (`docs/out-of-band/`): notes, and the bytes of the payloads they and
//! envelopes name. Message version 2.

use super::Message;
use crate::out_of_band::note::SignedClaim;
use crate::out_of_band::shelf::{CHUNK_BYTES, Chunk};
use bitcoin::Txid;
use bitcoin::VarInt;
use bitcoin::consensus::encode::{self, Decodable, Encodable};
use bitcoin::io::{Read, Write};

/// The most notes, or payload ids, one message carries: 46 kB of notes.
pub const MAX_NOTES_PER_MESSAGE: usize = 256;

/// The byte after the message type that says which of these it is.
mod discriminants {
    pub const GET_NOTES: u8 = 0;
    pub const NOTES: u8 = 1;
    pub const INVENTORY: u8 = 2;
    pub const GET_PAYLOAD: u8 = 3;
    pub const PAYLOAD: u8 = 4;
    pub const NOT_FOUND: u8 = 5;
}

/// A message about out-of-band payloads. A node with no out-of-band service
/// still answers each one ([`Self::answer_without_service`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutOfBandMessage {
    /// Ask for the notes the peer holds live. Answered with `Notes`.
    GetNotes,
    /// Notes whose payloads the sender accepted and serves. Sent on its own
    /// it is answered with `Ack`; it is also the answer to `GetNotes`.
    Notes(Vec<SignedClaim>),
    /// Ids of payloads the sender serves without a note: ones an envelope's
    /// commit names. Answered with `Ack`.
    Inventory(Vec<Txid>),
    /// Ask for a payload's bytes from an offset. Answered with `Payload` or
    /// `NotFound`.
    GetPayload { id: Txid, offset: u32 },
    /// Bytes of a payload.
    Payload(Chunk),
    /// The peer does not serve that payload, or it has no byte at that
    /// offset.
    NotFound(Txid),
}

impl OutOfBandMessage {
    /// Its name in the logs.
    pub fn message_type(&self) -> &'static str {
        match self {
            Self::GetNotes => "OutOfBand GetNotes",
            Self::Notes(_) => "OutOfBand Notes",
            Self::Inventory(_) => "OutOfBand Inventory",
            Self::GetPayload { .. } => "OutOfBand GetPayload",
            Self::Payload(_) => "OutOfBand Payload",
            Self::NotFound(_) => "OutOfBand NotFound",
        }
    }

    /// The answer of a node with no out-of-band service to this message.
    pub fn answer_without_service(&self) -> Message {
        match self {
            Self::GetNotes => Message::OutOfBand(Self::Notes(Vec::new())),
            Self::GetPayload { id, .. } => Message::OutOfBand(Self::NotFound(*id)),
            Self::Notes(_) | Self::Inventory(_) | Self::Payload(_) | Self::NotFound(_) => {
                Message::Ack
            }
        }
    }
}

fn encode_list<T: Encodable, W: Write + ?Sized>(
    list: &[T],
    w: &mut W,
) -> Result<usize, bitcoin::io::Error> {
    let mut len = VarInt::from(list.len()).consensus_encode(w)?;
    for item in list {
        len += item.consensus_encode(w)?;
    }
    Ok(len)
}

/// Read a list, refusing more than [`MAX_NOTES_PER_MESSAGE`] before
/// allocating.
fn decode_list<T: Decodable, R: Read + ?Sized>(r: &mut R) -> Result<Vec<T>, encode::Error> {
    let count = VarInt::consensus_decode(r)?.0;
    if count > MAX_NOTES_PER_MESSAGE as u64 {
        return Err(encode::Error::ParseFailed(
            "More out-of-band entries than one message carries",
        ));
    }
    (0..count).map(|_| T::consensus_decode(r)).collect()
}

impl Encodable for OutOfBandMessage {
    fn consensus_encode<W: Write + ?Sized>(&self, w: &mut W) -> Result<usize, bitcoin::io::Error> {
        use discriminants::*;
        match self {
            Self::GetNotes => GET_NOTES.consensus_encode(w),
            Self::Notes(notes) => Ok(NOTES.consensus_encode(w)? + encode_list(notes, w)?),
            Self::Inventory(ids) => Ok(INVENTORY.consensus_encode(w)? + encode_list(ids, w)?),
            Self::GetPayload { id, offset } => Ok(GET_PAYLOAD.consensus_encode(w)?
                + id.consensus_encode(w)?
                + offset.consensus_encode(w)?),
            Self::Payload(chunk) => {
                let mut len = PAYLOAD.consensus_encode(w)?;
                len += chunk.id.consensus_encode(w)?;
                len += chunk.size.consensus_encode(w)?;
                len += chunk.offset.consensus_encode(w)?;
                len += VarInt::from(chunk.bytes.len()).consensus_encode(w)?;
                w.write_all(&chunk.bytes)?;
                Ok(len + chunk.bytes.len())
            }
            Self::NotFound(id) => Ok(NOT_FOUND.consensus_encode(w)? + id.consensus_encode(w)?),
        }
    }
}

impl Decodable for OutOfBandMessage {
    fn consensus_decode<R: Read + ?Sized>(r: &mut R) -> Result<Self, encode::Error> {
        use discriminants::*;
        match u8::consensus_decode(r)? {
            GET_NOTES => Ok(Self::GetNotes),
            NOTES => Ok(Self::Notes(decode_list(r)?)),
            INVENTORY => Ok(Self::Inventory(decode_list(r)?)),
            GET_PAYLOAD => Ok(Self::GetPayload {
                id: Txid::consensus_decode(r)?,
                offset: u32::consensus_decode(r)?,
            }),
            PAYLOAD => {
                let id = Txid::consensus_decode(r)?;
                let size = u32::consensus_decode(r)?;
                let offset = u32::consensus_decode(r)?;
                let length = VarInt::consensus_decode(r)?.0;
                if length > CHUNK_BYTES as u64 {
                    return Err(encode::Error::ParseFailed(
                        "More payload bytes than one message carries",
                    ));
                }
                let mut bytes = vec![0u8; length as usize];
                r.read_exact(&mut bytes)?;
                Ok(Self::Payload(Chunk {
                    id,
                    size,
                    offset,
                    bytes,
                }))
            }
            NOT_FOUND => Ok(Self::NotFound(Txid::consensus_decode(r)?)),
            _ => Err(encode::Error::ParseFailed("Invalid out-of-band message")),
        }
    }
}

#[cfg(test)]
mod tests;
