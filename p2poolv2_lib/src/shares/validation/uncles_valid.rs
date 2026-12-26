// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A Bitcoin Cash share is valid only when every uncle it names is valid
//! (issue #262).
//!
//! Before this rule the uncle rules read only the chain's shape
//! (`validate_uncles`), and the PPLNS window credits every uncle a share
//! names, so an uncle this node had marked `Invalid` was paid 9/10 of its
//! weight and its nephew 1/10. A miner could mine part of its hashrate on
//! jobs whose Bitcoin Cash coinbase paid only itself, keep any block found,
//! and have its own next share name the invalid share as an uncle to be
//! paid for it by the pool as well.
//!
//! The verdict follows the uncle's own, which every node reaches the same
//! way, and never the order in which a node validates the two:
//!
//! - an uncle `Invalid`: the nephew is `Consensus` invalid;
//! - an uncle `BlockValid`, or on the confirmed chain: the uncle passes;
//! - any other uncle, not validated yet: the nephew is `Recoverable`, left
//!   for a later try once the uncle has its own verdict.
//!
//! It runs with the chain-context checks, in the payout zone only, where an
//! uncle is paid: below it a share is judged on its proof of work, and a
//! nephew there pays nobody. On Bitcoin, which follows upstream's rules,
//! the uncle's status is not read.
//!
//! These are share-chain rules (`BCH_UNCLES_VALID_RULE_TAG`). A Bitcoin
//! Cash node never sees them, except through which shares the coinbase of a
//! found block pays.

use super::{ChainStoreHandle, DefaultShareValidator, ValidationError};
use crate::config::Chain;
use crate::shares::share_block::ShareHeader;
use crate::store::block_tx_metadata::{BlockMetadata, ChainMembership, Status};
use bitcoin::BlockHash;
use std::collections::HashMap;

/// Name of the valid-uncles rule in Bitcoin Cash protocol strings: a share
/// is valid only when every uncle it names is valid. A node without it
/// accepts a share naming an `Invalid` uncle and pays that uncle and its
/// nephew, so it builds other coinbases and the two must not peer.
pub const BCH_UNCLES_VALID_RULE_TAG: &str = "uncles-valid";

/// The verdict on a nephew from the stored metadata of the uncles it names,
/// `None` for an uncle with no metadata row.
///
/// Any `Invalid` uncle makes the nephew `Consensus` invalid, whatever the
/// others' state, so a node that has settled one uncle and not another
/// reaches the same verdict as one that has settled both. Otherwise an
/// uncle neither `BlockValid` nor on the confirmed chain, or with no
/// metadata, makes it `Recoverable`.
fn check_uncle_statuses(
    uncles: &[(BlockHash, Option<&BlockMetadata>)],
) -> Result<(), ValidationError> {
    if let Some((uncle, _)) = uncles
        .iter()
        .find(|(_, metadata)| metadata.is_some_and(|metadata| metadata.status == Status::Invalid))
    {
        return Err(ValidationError::consensus(format!(
            "Uncle {uncle} is Invalid, so the share naming it is too"
        )));
    }
    match uncles
        .iter()
        .find(|(_, metadata)| !metadata.is_some_and(is_valid_uncle))
    {
        Some((uncle, _)) => Err(ValidationError::recoverable(format!(
            "Uncle {uncle} is not validated yet"
        ))),
        None => Ok(()),
    }
}

/// Whether an uncle's metadata shows it valid: `BlockValid`, or on the
/// confirmed chain, as the organise worker's parent gate counts a parent.
fn is_valid_uncle(metadata: &BlockMetadata) -> bool {
    metadata.status == Status::BlockValid || metadata.chain == ChainMembership::Confirmed
}

impl DefaultShareValidator {
    /// On Bitcoin Cash, every uncle `share_header` names must be valid
    /// ([`check_uncle_statuses`]). The uncles' metadata is read in one
    /// batch; a failed read is a store fault.
    pub(super) fn validate_uncles_valid(
        &self,
        share_header: &ShareHeader,
        chain_store_handle: &ChainStoreHandle,
    ) -> Result<(), ValidationError> {
        if self.chain != Chain::BitcoinCash || share_header.uncles.is_empty() {
            return Ok(());
        }
        let metadata_by_hash: HashMap<BlockHash, BlockMetadata> = chain_store_handle
            .get_block_metadata_batch(&share_header.uncles)
            .map_err(|error| {
                ValidationError::store_access(format!(
                    "Failed to read uncle metadata for the uncle status check: {error}"
                ))
            })?
            .into_iter()
            .collect();
        let uncles: Vec<(BlockHash, Option<&BlockMetadata>)> = share_header
            .uncles
            .iter()
            .map(|uncle| (*uncle, metadata_by_hash.get(uncle)))
            .collect();
        check_uncle_statuses(&uncles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shares::validation::{FailureKind, PoolDifficulty, PplnsWindow, ShareValidator};
    use crate::store::writer::StoreError;
    use crate::test_utils::{PUBKEY_2G, PUBKEY_G, TestShareBlockBuilder};
    use bitcoin::Work;
    use bitcoin::hashes::Hash;
    use std::sync::{Arc, RwLock};

    fn metadata(status: Status, chain: ChainMembership) -> BlockMetadata {
        BlockMetadata {
            expected_height: Some(20),
            chain_work: Work::from_le_bytes([0u8; 32]),
            status,
            chain,
        }
    }

    fn uncle_hash(byte: u8) -> BlockHash {
        BlockHash::from_byte_array([byte; 32])
    }

    #[test]
    fn a_block_valid_uncle_passes() {
        let valid = metadata(Status::BlockValid, ChainMembership::None);

        assert!(check_uncle_statuses(&[(uncle_hash(1), Some(&valid))]).is_ok());
    }

    /// On the confirmed chain counts as valid, as for a parent: below the
    /// prune height a confirmed share may stay `HeaderValid`.
    #[test]
    fn a_confirmed_uncle_passes() {
        let confirmed = metadata(Status::HeaderValid, ChainMembership::Confirmed);

        assert!(check_uncle_statuses(&[(uncle_hash(1), Some(&confirmed))]).is_ok());
    }

    #[test]
    fn an_invalid_uncle_is_consensus() {
        let invalid = metadata(Status::Invalid, ChainMembership::None);

        let error = check_uncle_statuses(&[(uncle_hash(1), Some(&invalid))]).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("is Invalid"), "{error}");
    }

    /// An uncle whose header is organised but whose body is not validated
    /// yet may still be valid: the nephew waits.
    #[test]
    fn a_header_valid_uncle_is_recoverable() {
        let header_valid = metadata(Status::HeaderValid, ChainMembership::Candidate);

        let error = check_uncle_statuses(&[(uncle_hash(1), Some(&header_valid))]).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(error.to_string().contains("not validated yet"), "{error}");
    }

    #[test]
    fn a_pending_uncle_is_recoverable() {
        let pending = metadata(Status::Pending, ChainMembership::None);

        let error = check_uncle_statuses(&[(uncle_hash(1), Some(&pending))]).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    #[test]
    fn an_uncle_without_metadata_is_recoverable() {
        let error = check_uncle_statuses(&[(uncle_hash(1), None)]).unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
    }

    /// An `Invalid` uncle decides the verdict even after an uncle not yet
    /// validated, so a node that has settled only the invalid one agrees
    /// with a node that has settled both.
    #[test]
    fn an_invalid_uncle_after_an_unvalidated_one_is_consensus() {
        let header_valid = metadata(Status::HeaderValid, ChainMembership::Candidate);
        let invalid = metadata(Status::Invalid, ChainMembership::None);

        let error = check_uncle_statuses(&[
            (uncle_hash(1), Some(&header_valid)),
            (uncle_hash(2), Some(&invalid)),
        ])
        .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains(&uncle_hash(2).to_string()));
    }

    /// One uncle not yet validated beside a valid one leaves the nephew
    /// waiting.
    #[test]
    fn a_valid_uncle_beside_an_unvalidated_one_is_recoverable() {
        let valid = metadata(Status::BlockValid, ChainMembership::None);
        let header_valid = metadata(Status::HeaderValid, ChainMembership::None);

        let error = check_uncle_statuses(&[
            (uncle_hash(1), Some(&valid)),
            (uncle_hash(2), Some(&header_valid)),
        ])
        .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Recoverable);
        assert!(error.to_string().contains(&uncle_hash(2).to_string()));
    }

    #[test]
    fn a_share_naming_no_uncles_passes() {
        assert!(check_uncle_statuses(&[]).is_ok());
    }

    /// The validator reads each named uncle's metadata and refuses a
    /// Bitcoin Cash share naming an `Invalid` one.
    #[test]
    fn a_bitcoin_cash_share_naming_an_invalid_uncle_is_consensus() {
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let uncle_hash = uncle.block_hash();
        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle_hash])
            .miner_pubkey(PUBKEY_2G)
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata_batch()
            .withf(move |hashes| hashes == [uncle_hash])
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| (*hash, metadata(Status::Invalid, ChainMembership::None)))
                    .collect())
            });
        let validator =
            DefaultShareValidator::new(PoolDifficulty::default()).for_chain(Chain::BitcoinCash);

        let error = validator
            .validate_uncles_valid(&share.header, &chain_store_handle)
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
    }

    /// Chain-context validation, which the organise worker runs before it
    /// promotes a share, refuses the same share before any other check.
    #[test]
    fn chain_context_validation_refuses_a_share_naming_an_invalid_uncle() {
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .miner_pubkey(PUBKEY_2G)
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| (*hash, metadata(Status::Invalid, ChainMembership::None)))
                    .collect())
            });
        let validator =
            DefaultShareValidator::new(PoolDifficulty::default()).for_chain(Chain::BitcoinCash);

        let error = validator
            .validate_with_chain_context(
                &share,
                &chain_store_handle,
                Arc::new(RwLock::new(PplnsWindow::default())),
            )
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::Consensus);
        assert!(error.to_string().contains("is Invalid"));
    }

    /// The same share naming a `BlockValid` uncle passes.
    #[test]
    fn a_bitcoin_cash_share_naming_a_valid_uncle_passes() {
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .miner_pubkey(PUBKEY_2G)
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|hashes| {
                Ok(hashes
                    .iter()
                    .map(|hash| (*hash, metadata(Status::BlockValid, ChainMembership::None)))
                    .collect())
            });
        let validator =
            DefaultShareValidator::new(PoolDifficulty::default()).for_chain(Chain::BitcoinCash);

        assert!(
            validator
                .validate_uncles_valid(&share.header, &chain_store_handle)
                .is_ok()
        );
    }

    /// A failed metadata read is a store fault, not a verdict on the share.
    #[test]
    fn a_failed_uncle_metadata_read_is_a_store_fault() {
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .miner_pubkey(PUBKEY_2G)
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle
            .expect_get_block_metadata_batch()
            .returning(|_| Err(StoreError::Database("disk failure".to_string())));
        let validator =
            DefaultShareValidator::new(PoolDifficulty::default()).for_chain(Chain::BitcoinCash);

        let error = validator
            .validate_uncles_valid(&share.header, &chain_store_handle)
            .unwrap_err();

        assert_eq!(error.kind(), FailureKind::StoreAccess);
    }

    /// Bitcoin follows upstream: the uncle's status is not read.
    #[test]
    fn a_bitcoin_share_naming_an_invalid_uncle_is_not_checked() {
        let uncle = TestShareBlockBuilder::new().miner_pubkey(PUBKEY_G).build();
        let share = TestShareBlockBuilder::new()
            .uncles(vec![uncle.block_hash()])
            .miner_pubkey(PUBKEY_2G)
            .build();
        let mut chain_store_handle = ChainStoreHandle::default();
        chain_store_handle.expect_get_block_metadata_batch().never();
        let validator = DefaultShareValidator::new(PoolDifficulty::default());

        assert!(
            validator
                .validate_uncles_valid(&share.header, &chain_store_handle)
                .is_ok()
        );
    }
}
