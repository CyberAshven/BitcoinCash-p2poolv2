// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The accepted payloads this node offers its peers: their bytes, and the
//! notes that announce them.
//!
//! The task that trades notes with the pool ([`crate::out_of_band::notes`])
//! fills it; the message handlers of each peer read it, so serving a payload
//! never waits on a check.

use crate::node::messages::out_of_band::{MAX_NOTES_PER_MESSAGE, OutOfBandMessage};
use crate::out_of_band::note::SignedClaim;
use bitcoin::Txid;
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

/// The most bytes of a payload one message carries. A megabyte takes four
/// requests, and each answers within a request's ten seconds at 27 kB a
/// second, which Tor and I2P manage.
pub const CHUNK_BYTES: usize = 256 * 1024;

/// A payload on the shelf.
#[derive(Debug, Clone)]
struct Shelved {
    bytes: Arc<[u8]>,
    /// The note that announces it; none for one that came in an envelope.
    note: Option<SignedClaim>,
}

/// A part of a payload's bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// The payload's id.
    pub id: Txid,
    /// The size of the whole payload.
    pub size: u32,
    /// Where in it these bytes start.
    pub offset: u32,
    /// At most [`CHUNK_BYTES`] of it.
    pub bytes: Vec<u8>,
}

/// The payloads this node offers its peers. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct Shelf {
    payloads: Arc<RwLock<HashMap<Txid, Shelved>>>,
}

impl Shelf {
    /// Offer `bytes`, the payload `id`, announced by `note` if it has one.
    pub fn put(&self, id: Txid, bytes: Vec<u8>, note: Option<SignedClaim>) {
        self.write(|payloads| {
            payloads.insert(
                id,
                Shelved {
                    bytes: bytes.into(),
                    note,
                },
            );
        });
    }

    /// Announce the payload `id` with `note` from now on, or by its id
    /// alone.
    pub fn announce_with(&self, id: &Txid, note: Option<SignedClaim>) {
        self.write(|payloads| {
            if let Some(shelved) = payloads.get_mut(id) {
                shelved.note = note;
            }
        });
    }

    /// Stop offering the payload `id`.
    pub fn remove(&self, id: &Txid) {
        self.write(|payloads| {
            payloads.remove(id);
        });
    }

    /// The bytes of the payload `id` from `offset`, at most
    /// [`CHUNK_BYTES`]. `None` when it is not offered or has no byte there.
    pub fn chunk(&self, id: &Txid, offset: u32) -> Option<Chunk> {
        let bytes = Arc::clone(&self.read().get(id)?.bytes);
        let start = usize::try_from(offset).ok()?;
        let rest = bytes.get(start..).filter(|rest| !rest.is_empty())?;
        Some(Chunk {
            id: *id,
            size: u32::try_from(bytes.len()).ok()?,
            offset,
            bytes: rest[..rest.len().min(CHUNK_BYTES)].to_vec(),
        })
    }

    /// The answer to `request` when it asks for something: the live notes,
    /// or bytes of a payload. `None` when it tells something instead.
    pub fn answer(&self, request: &OutOfBandMessage) -> Option<OutOfBandMessage> {
        match request {
            OutOfBandMessage::GetNotes => {
                Some(OutOfBandMessage::Notes(self.notes(MAX_NOTES_PER_MESSAGE)))
            }
            OutOfBandMessage::GetPayload { id, offset } => Some(match self.chunk(id, *offset) {
                Some(chunk) => OutOfBandMessage::Payload(chunk),
                None => OutOfBandMessage::NotFound(*id),
            }),
            OutOfBandMessage::Notes(_)
            | OutOfBandMessage::Inventory(_)
            | OutOfBandMessage::Payload(_)
            | OutOfBandMessage::NotFound(_) => None,
        }
    }

    /// The note that announces the payload `id`, if it is offered with one.
    pub fn note(&self, id: &Txid) -> Option<SignedClaim> {
        self.read().get(id)?.note.clone()
    }

    /// The live notes, at most `limit`, highest claimed fee first.
    pub fn notes(&self, limit: usize) -> Vec<SignedClaim> {
        let mut notes: Vec<SignedClaim> = self
            .read()
            .values()
            .filter_map(|shelved| shelved.note.clone())
            .collect();
        notes.sort_by_key(|note| (std::cmp::Reverse(note.claim.fee), note.claim.id));
        notes.truncate(limit);
        notes
    }

    /// How many payloads are offered.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// Whether none is.
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<Txid, Shelved>> {
        self.payloads.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, change: impl FnOnce(&mut HashMap<Txid, Shelved>)) {
        change(
            &mut self
                .payloads
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

#[cfg(test)]
mod tests;
