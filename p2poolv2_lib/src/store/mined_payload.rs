// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The out-of-band payloads this node saw mined, for what the pool earned
//! with them (`docs/out-of-band/`).
//!
//! The out-of-band service records each payload it held when a block on the
//! active chain mines it, whoever found the block: the node learns only later
//! which blocks are the pool's. A read joins each record to the pool's blocks
//! in AcceptedFoundBlocks, so a payload counts while its block is one of
//! them, and no longer once a reorganisation takes that block off the chain.
//! No share validity or payout rule depends on it.

use super::{ColumnFamily, Store, found_block::found_block_key, writer::StoreError};
use bitcoin::consensus::encode;
use bitcoin::{BlockHash, Txid};
use serde::Serialize;

/// Size of a record's key: the found block key of the block that mined the
/// payload (a big endian height, then its hash), then the payload's id.
const KEY_LENGTH: usize = 8 + 32 + 32;

/// An out-of-band payload a block on the active chain mined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MinedPayload {
    /// Its id: its txid, or the package hash.
    pub id: Txid,
    /// Its fee in satoshis.
    pub fee: u64,
    /// Its size in bytes.
    pub size: u64,
    /// The height of the next block when this node took it.
    pub taken_at: u32,
    /// The height of the block that mined it.
    pub mined_at: u32,
    /// The hash of that block.
    pub block: BlockHash,
}

/// A payload one of the pool's blocks mined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EarnedPayload {
    #[serde(flatten)]
    pub mined: MinedPayload,
    /// The pool's blocks that could have mined it, up to the one that did:
    /// 1 when the first did. A block found at the height the payload came at
    /// counts only if it mined it, since other nodes may have heard of the
    /// payload too late.
    pub pool_blocks: u64,
}

/// What the pool earned with out-of-band payloads, as far as this node saw.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PoolIncome {
    /// Payloads the pool's blocks mined.
    pub payloads: u64,
    /// Their fees in all, in satoshis.
    pub fees: u64,
    /// The newest of them, newest first.
    pub latest: Vec<EarnedPayload>,
}

impl MinedPayload {
    fn key(&self) -> Vec<u8> {
        let mut key = found_block_key(u64::from(self.mined_at), &self.block);
        key.extend_from_slice(&encode::serialize(&self.id));
        key
    }

    fn value(&self) -> Vec<u8> {
        encode::serialize(&(self.fee, self.size, self.taken_at))
    }

    fn decode(key: &[u8], value: &[u8]) -> Result<Self, StoreError> {
        if key.len() != KEY_LENGTH {
            return Err(StoreError::Serialization(format!(
                "Mined payload key of {} bytes",
                key.len()
            )));
        }
        let (height, hashes) = key.split_at(8);
        let (block, id) = hashes.split_at(32);
        let mined_at = height
            .try_into()
            .map(u64::from_be_bytes)
            .ok()
            .and_then(|height| u32::try_from(height).ok())
            .ok_or_else(|| {
                StoreError::Serialization(format!("Invalid mined payload height: {height:?}"))
            })?;
        let (fee, size, taken_at) = encode::deserialize(value)?;
        Ok(Self {
            id: encode::deserialize(id)?,
            fee,
            size,
            taken_at,
            mined_at,
            block: encode::deserialize(block)?,
        })
    }
}

impl Store {
    /// Keep that a block on the active chain mined a payload.
    pub(crate) fn record_mined_payload(&self, mined: &MinedPayload) -> Result<(), StoreError> {
        let column_family = self.db.cf_handle(&ColumnFamily::MinedPayloads).unwrap();
        let mut batch = Self::get_write_batch();
        batch.put_cf(&column_family, mined.key(), mined.value());
        self.commit_batch(batch)?;
        Ok(())
    }

    /// What the pool earned with out-of-band payloads, with the `latest`
    /// newest of them. A store opened read-only from before they were kept
    /// has none.
    pub fn get_pool_income(&self, latest: usize) -> Result<PoolIncome, StoreError> {
        let mut income = PoolIncome::default();
        let Some(column_family) = self.db.cf_handle(&ColumnFamily::MinedPayloads) else {
            return Ok(income);
        };
        for item in self
            .db
            .iterator_cf(&column_family, rocksdb::IteratorMode::End)
        {
            let (key, value) = item?;
            let mined = MinedPayload::decode(&key, &value)?;
            if !self.is_accepted_found_block(u64::from(mined.mined_at), &mined.block)? {
                continue;
            }
            income.payloads += 1;
            income.fees = income.fees.saturating_add(mined.fee);
            if income.latest.len() < latest {
                let pool_blocks = self
                    .count_accepted_found_blocks(
                        u64::from(mined.taken_at) + 1,
                        u64::from(mined.mined_at),
                    )?
                    .max(1);
                income.latest.push(EarnedPayload { mined, pool_blocks });
            }
        }
        Ok(income)
    }
}

#[cfg(test)]
mod tests;
