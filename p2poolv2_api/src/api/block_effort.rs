// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The effort of the pool's blocks, as the API and the dashboard show it: the
//! work the pool did for a block over the work the chain required of it.

use p2poolv2_lib::shares::chain::chain_store_handle::ChainStoreHandle;
use p2poolv2_lib::store::found_block::{EffortSnapshot, FoundBlock, LatestFoundBlocks};
use p2poolv2_lib::store::writer::StoreError;
use serde::Serialize;
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

/// The effort of `block` as the API and the dashboard show it: the pool's work
/// for it over the difficulty the chain required at its height, which
/// `chain_store_handle` derives at read time
/// (`ChainStoreHandle::effort_inputs`). Where the chain cannot be determined
/// the block's own nBits stand in.
pub(crate) fn shown_effort(
    block: &FoundBlock,
    chain_store_handle: &ChainStoreHandle,
) -> Option<EffortSnapshot> {
    let snapshot = block.effort?;
    let inputs = chain_store_handle.effort_inputs(block);
    Some(EffortSnapshot {
        work: snapshot.work,
        network_difficulty: inputs.chain_difficulty.or(snapshot.network_difficulty),
    })
}

/// `work` as a fraction of the network difficulty, over 1.0 when it took more
/// work than a block takes on average. `None` without a positive difficulty to
/// divide by.
pub(crate) fn effort_ratio(work: f64, network_difficulty: Option<f64>) -> Option<f64> {
    let difficulty =
        network_difficulty.filter(|difficulty| difficulty.is_finite() && *difficulty > 0.0)?;
    Some(work / difficulty).filter(|ratio| ratio.is_finite())
}

/// The mean of `efforts`, leaving out finds without one.
fn effort_average(efforts: &[Option<f64>]) -> Option<f64> {
    let (total, count) = efforts
        .iter()
        .flatten()
        .fold((0.0, 0_usize), |(total, count), effort| {
            (total + effort, count + 1)
        });
    (count > 0).then(|| total / count as f64)
}

/// The mean efforts of the newest 10, 50 and 100 finds, and of every find.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct EffortAverages {
    pub newest_10: Option<f64>,
    pub newest_50: Option<f64>,
    pub newest_100: Option<f64>,
    pub all: Option<f64>,
}

impl EffortAverages {
    /// The averages of `efforts`, which has every find's, newest first.
    fn of(efforts: &[Option<f64>]) -> Self {
        let newest = |finds: usize| effort_average(&efforts[..efforts.len().min(finds)]);
        Self {
            newest_10: newest(10),
            newest_50: newest(50),
            newest_100: newest(100),
            all: effort_average(efforts),
        }
    }
}

/// The finds [`EffortAverages`] were worked out from: how many, and the newest.
type AveragedFinds = (usize, Option<FoundBlock>);

/// The [`EffortAverages`] of the pool's finds, worked out again only when
/// those change: that takes some ten reads for every block the pool ever found.
#[derive(Default)]
pub(crate) struct EffortAveragesCache {
    kept: Mutex<Option<(AveragedFinds, EffortAverages)>>,
    /// Held by the one request that works them out again. No other waits for
    /// it: each has one of the few store reads that the API does at a time.
    recount: Mutex<()>,
}

impl EffortAveragesCache {
    /// The averages of the finds `chain_store_handle` holds, `latest` being
    /// the newest of them and the count of all. While another request works
    /// them out again, those from before, if any.
    pub(crate) fn averages(
        &self,
        chain_store_handle: &ChainStoreHandle,
        latest: &LatestFoundBlocks,
    ) -> Result<EffortAverages, StoreError> {
        let finds = (latest.counted, latest.found_blocks.first().cloned());
        let kept = self.kept().clone();
        if let Some((averaged, averages)) = &kept
            && *averaged == finds
        {
            return Ok(*averages);
        }
        let _recount = match self.recount.try_lock() {
            Ok(recount) => recount,
            Err(TryLockError::Poisoned(recount)) => recount.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Ok(kept.map(|(_, averages)| averages).unwrap_or_default());
            }
        };
        let efforts: Vec<Option<f64>> = chain_store_handle
            .get_found_blocks()?
            .iter()
            .rev()
            .map(|block| {
                let effort = shown_effort(block, chain_store_handle)?;
                effort_ratio(effort.work, effort.network_difficulty)
            })
            .collect();
        let averages = EffortAverages::of(&efforts);
        *self.kept() = Some((finds, averages));
        Ok(averages)
    }

    fn kept(&self) -> MutexGuard<'_, Option<(AveragedFinds, EffortAverages)>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::BlockHash;
    use bitcoin::hashes::Hash;
    use p2poolv2_lib::test_utils::setup_test_chain_store_handle;

    #[test]
    fn effort_ratio_requires_a_finite_work_and_a_positive_difficulty() {
        assert_eq!(effort_ratio(460.5, None), None);
        assert_eq!(effort_ratio(460.5, Some(0.0)), None);
        assert_eq!(effort_ratio(460.5, Some(-1.0)), None);
        assert_eq!(effort_ratio(460.5, Some(f64::NAN)), None);
        assert_eq!(effort_ratio(460.5, Some(f64::INFINITY)), None);
        assert_eq!(effort_ratio(f64::NAN, Some(447_000.0)), None);
        assert_eq!(effort_ratio(f64::INFINITY, Some(447_000.0)), None);
        assert_eq!(
            effort_ratio(460.5, Some(447_000.0)),
            Some(460.5 / 447_000.0)
        );
    }

    #[test]
    fn effort_average_leaves_out_finds_without_an_effort() {
        assert_eq!(effort_average(&[Some(10.0), None, Some(3.0)]), Some(6.5));
        assert_eq!(effort_average(&[None]), None);
        assert_eq!(effort_average(&[]), None);
    }

    #[test]
    fn each_average_covers_its_own_number_of_the_newest_finds() {
        let mut efforts = vec![Some(1.0); 10];
        efforts.resize(50, Some(2.0));
        efforts.resize(100, Some(3.0));
        efforts.resize(200, Some(4.0));

        assert_eq!(
            EffortAverages::of(&efforts),
            EffortAverages {
                newest_10: Some(1.0),
                newest_50: Some(1.8),
                newest_100: Some(2.4),
                all: Some(3.2),
            }
        );
    }

    #[test]
    fn a_young_pool_averages_the_finds_it_has() {
        assert_eq!(
            EffortAverages::of(&[Some(1.0), Some(3.0)]),
            EffortAverages {
                newest_10: Some(2.0),
                newest_50: Some(2.0),
                newest_100: Some(2.0),
                all: Some(2.0),
            }
        );
        assert_eq!(EffortAverages::of(&[]), EffortAverages::default());
    }

    /// The averages follow a new find, the effort kept for it a moment later,
    /// and a reorganisation that takes it away again.
    #[tokio::test]
    async fn the_averages_are_worked_out_again_when_the_finds_change() {
        let (chain, _temp_dir) = setup_test_chain_store_handle(true).await;
        let block_at = |bitcoin_height: u64| FoundBlock {
            bitcoin_height,
            bitcoin_blockhash: BlockHash::from_byte_array([bitcoin_height as u8; 32]),
            share_blockhash: BlockHash::all_zeros(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        let effort_of = |work: f64| EffortSnapshot {
            work,
            network_difficulty: Some(10.0),
        };
        let cache = EffortAveragesCache::default();
        let averages = || {
            let latest = chain.get_latest_found_blocks(1, usize::MAX).unwrap();
            cache.averages(&chain, &latest).unwrap().all
        };
        assert_eq!(averages(), None);

        let (older, newest) = (block_at(100), block_at(101));
        chain
            .record_accepted_found_block(older.clone())
            .await
            .unwrap();
        chain
            .set_accepted_found_block_effort(older.bitcoin_blockhash, effort_of(10.0))
            .await
            .unwrap();
        assert_eq!(averages(), Some(1.0));

        chain
            .record_accepted_found_block(newest.clone())
            .await
            .unwrap();
        assert_eq!(averages(), Some(1.0));
        chain
            .set_accepted_found_block_effort(newest.bitcoin_blockhash, effort_of(30.0))
            .await
            .unwrap();
        assert_eq!(averages(), Some(2.0));

        chain.record_orphaned_found_block(newest).await.unwrap();
        assert_eq!(averages(), Some(1.0));
    }

    /// The reads of a long list take a while, and every request that waited for
    /// them would hold one of the few that the API does at a time.
    #[tokio::test]
    async fn no_request_waits_for_another_that_works_the_averages_out() {
        let (chain, _temp_dir) = setup_test_chain_store_handle(true).await;
        let block = FoundBlock {
            bitcoin_height: 100,
            bitcoin_blockhash: BlockHash::from_byte_array([1; 32]),
            share_blockhash: BlockHash::all_zeros(),
            bitcoin_time: 1_700_000_000,
            miner_bitcoin_address: "miner".to_string(),
            effort: None,
        };
        let cache = EffortAveragesCache::default();
        let averages = || {
            let latest = chain.get_latest_found_blocks(1, usize::MAX).unwrap();
            cache.averages(&chain, &latest).unwrap()
        };
        chain
            .record_accepted_found_block(block.clone())
            .await
            .unwrap();
        let in_work = cache.recount.lock().unwrap();
        assert_eq!(averages(), EffortAverages::default());
        drop(in_work);
        let before = averages();

        let snapshot = EffortSnapshot {
            work: 30.0,
            network_difficulty: Some(10.0),
        };
        chain
            .set_accepted_found_block_effort(block.bitcoin_blockhash, snapshot)
            .await
            .unwrap();
        let in_work = cache.recount.lock().unwrap();
        assert_eq!(averages(), before);
        drop(in_work);
        assert_eq!(averages().all, Some(3.0));
    }
}
