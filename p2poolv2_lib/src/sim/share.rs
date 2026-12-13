// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Synthetic share construction.
//!
//! Builds an [`Emission`] that is structurally identical to one a real stratum
//! miner would produce, except the header nonce satisfies no target (PoW is
//! stubbed under the `sim` feature). It reuses the real work-building path:
//! [`insert_miner_job`] inserts a per-miner job (commitment + coinbase +
//! merkle branches + nsecs), and the bitcoin header is assembled from the job
//! exactly as a Stratum V2 share's is, so the bitcoin header merkle root
//! matches what the receive-side `validate_bitcoin_payout`
//! reconstructs. See `docs/simulation/load-test-plan.md`.

use crate::address::share_owner::ShareOwner;
use crate::shares::band::JobBand;
use crate::shares::coinbase_proof::CoinbaseProof;
use crate::shares::share_block::ShareHeader;
use crate::shares::weak::WeakShare;
use crate::stratum::emission::Emission;
use crate::stratum::work::difficulty::validate::build_coinbase_from_components;
use crate::stratum::work::gbt::compute_merkle_root_from_branches;
use crate::stratum::work::prepared_notify::{PreparedNotifyParams, insert_miner_job};
use crate::stratum::work::tracker::JobTracker;
use bitcoin::block::Header;
use bitcoin::{BlockHash, CompactTarget};
use p2poolv2_wallet::payout_address::PayoutAddress;
use std::str::FromStr;
use std::sync::Arc;

/// A synthetic share ready to emit, plus the bitcoin coinbase it was built
/// with (reused on a block-find to assemble the real regtest block, since the
/// coinbase already carries the PPLNS payout distribution).
pub struct BuiltShare {
    pub emission: Emission,
    pub coinbase: bitcoin::Transaction,
}

/// Error building a synthetic share.
#[derive(Debug)]
pub struct SimShareError(pub String);

impl std::fmt::Display for SimShareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sim share error: {}", self.0)
    }
}

impl std::error::Error for SimShareError {}

/// Inputs to build one synthetic share emission.
pub struct SimShareParams<'a> {
    /// Prepared notify parameters for the current template + share-chain tip.
    pub prepared: &'a PreparedNotifyParams,
    /// This node's payout address on the chain it mines. On Bitcoin Cash it
    /// is the decoded CashAddr, carried as a `bitcoin::Address` under the
    /// matching legacy network.
    pub miner_address: &'a PayoutAddress,
    /// This node's share chain identity, owning the share coinbase output:
    /// a taproot program on Bitcoin, a P2PKH key hash on Bitcoin Cash.
    pub share_owner: ShareOwner,
    /// Job tracker the per-miner job is inserted into.
    pub tracker: &'a JobTracker,
    /// Pool-assigned extranonce1 (4 bytes) as hex (8 chars).
    pub enonce1_hex: &'a str,
    /// Miner extranonce2 (8 bytes) as hex (16 chars).
    pub enonce2_hex: &'a str,
    /// Header nonce (arbitrary — PoW is not satisfied).
    pub nonce: u32,
    /// Header time (seconds since epoch).
    pub ntime: u32,
    /// The band of a heavier miner's job (`shares::band::heavier_job_band`);
    /// `None` mines at the minimum.
    pub job_band: Option<JobBand>,
}

/// Build a synthetic [`Emission`] for one share.
///
/// Inserts a per-miner job into `tracker`, assembles a bitcoin header whose
/// merkle root is consistent with the job's coinbase + template branches, and
/// returns the emission ready to be sent on the emissions channel (where the
/// normal pipeline — `handle_stratum_share` → store → broadcast — takes over).
pub fn build_sim_emission(params: SimShareParams<'_>) -> Result<BuiltShare, SimShareError> {
    let miner_prepared = params
        .prepared
        .for_miner(None, Some(params.miner_address))
        .map_err(|error| SimShareError(error.to_string()))?;
    let prepared = miner_prepared.as_deref().unwrap_or(params.prepared);
    // Insert a per-miner job: commitment, per-miner coinbase2, nsecs, branches.
    let (job_id, _coinbase2) = insert_miner_job(
        prepared,
        Some(params.miner_address),
        Some(params.share_owner),
        params.job_band,
        None,
        params.tracker,
    );
    let job = params
        .tracker
        .get_job(job_id)
        .ok_or_else(|| SimShareError("job missing from tracker after insert".into()))?;

    // Assemble the bitcoin coinbase + merkle root exactly as a Stratum V2
    // share's are, so the receive-side merkle check passes.
    let coinbase = build_coinbase_from_components(
        &job.coinbase1,
        params.enonce1_hex,
        params.enonce2_hex,
        &job.coinbase2,
    )
    .map_err(|e| SimShareError(format!("build coinbase: {e}")))?;
    let merkle_root =
        compute_merkle_root_from_branches(coinbase.compute_txid(), &job.template_merkle_branches);

    let template = &job.blocktemplate;
    let prev_blockhash = BlockHash::from_str(&template.previousblockhash)
        .map_err(|e| SimShareError(format!("bad previousblockhash: {e}")))?;
    let bits = CompactTarget::from_unprefixed_hex(&template.bits)
        .map_err(|e| SimShareError(format!("bad bits: {e}")))?;

    // No version rolling in the sim: use the template version verbatim.
    let header = Header {
        version: bitcoin::block::Version::from_consensus(template.version),
        prev_blockhash,
        merkle_root,
        time: params.ntime,
        bits,
        nonce: params.nonce,
    };

    let share_commitment = job
        .share_commitment
        .clone()
        .ok_or_else(|| SimShareError("job has no share commitment".into()))?;
    let coinbase_proof =
        CoinbaseProof::from_coinbase(&coinbase, share_commitment.share_witness_root)
            .map_err(|e| SimShareError(format!("build coinbase proof: {e}")))?;

    let emission = Emission {
        header,
        blocktemplate: job.blocktemplate.clone(),
        share_commitment,
        template_merkle_branches: job.template_merkle_branches.clone(),
        bitcoin_coinbase: coinbase.clone(),
        coinbase_proof,
        share_transactions: Arc::clone(&job.share_transactions),
        weak_shares: Arc::clone(&job.weak_shares),
    };

    Ok(BuiltShare { emission, coinbase })
}

/// The weak share a synthetic proof makes when the sim's emitter draws it
/// short of the share target (`shares::weak`): the share header the emission
/// gives, with its coinbase's scriptSig and total value and the job's merkle
/// branch, as stratum builds one from a real submission.
pub fn weak_share_from_emission(emission: &Emission) -> Option<WeakShare> {
    let header = ShareHeader::from_commitment_and_header(
        emission.share_commitment.clone(),
        emission.header,
        u64::from(emission.blocktemplate.height),
        emission.coinbase_proof,
    );
    let coinbase_script_sig = emission.bitcoin_coinbase.input.first()?.script_sig.clone();
    let coinbase_value = emission
        .bitcoin_coinbase
        .output
        .iter()
        .map(|output| output.value.to_sat())
        .sum();
    Some(WeakShare {
        header,
        coinbase_script_sig,
        coinbase_value,
        merkle_branch: emission.template_merkle_branches.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounting::OutputPair;
    use crate::shares::handle_stratum_share::handle_stratum_share;
    use crate::shares::share_commitment::ShareCommitment;
    use crate::stratum::work::block_template::BlockTemplate;
    use crate::stratum::work::coinbase::{
        build_bitcoin_coinbase_transaction, parse_bitcoin_coinbase_fields,
    };
    use crate::stratum::work::prepared_notify::PreparedNotifyParamsBuilder;
    use crate::stratum::work::tracker::start_tracker_actor;
    use crate::test_utils::make_test_share_program;
    use bitcoin::Address;
    use bitcoin::transaction::Version;
    use bitcoin::{Amount, CompactTarget, CompressedPublicKey, Network};

    #[mockall_double::double]
    use crate::shares::chain::chain_store_handle::ChainStoreHandle;

    /// A whole coinbase tag, as a node writes it: the sim reads it back
    /// whatever its lines and length.
    const POOL_SIGNATURE: &[u8] = b"P2Poolv2\x0fsim_pool\x0fBCHN 29.2.1 sim\x0fzg690z";

    fn test_template() -> BlockTemplate {
        let data =
            include_str!("../../../p2poolv2_tests/test_data/gbt/regtest/ckpool/one-txn/gbt.json");
        serde_json::from_str(data).expect("parse BlockTemplate")
    }

    fn test_address() -> PayoutAddress {
        let pubkey: CompressedPublicKey =
            "020202020202020202020202020202020202020202020202020202020202020202"
                .parse()
                .unwrap();
        Address::p2wpkh(&pubkey, Network::Regtest).into()
    }

    fn build_prepared(template: std::sync::Arc<BlockTemplate>) -> PreparedNotifyParams {
        let output_distribution = vec![OutputPair {
            address: test_address(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];
        PreparedNotifyParamsBuilder::new(template, output_distribution, POOL_SIGNATURE, false)
            .bits(CompactTarget::from_consensus(0x1d00ffff))
            .build()
            .expect("prepared build")
    }

    /// The crux: a synthetic emission's bitcoin header merkle root must equal
    /// what the receive-side `validate_bitcoin_payout` reconstructs from the
    /// share header (commitment) + template branches. This proves a synthetic
    /// share will pass the bitcoin-merkle-root validation on peers.
    #[tokio::test]
    async fn emission_merkle_root_matches_validation_reconstruction() {
        let template = std::sync::Arc::new(test_template());
        let prepared = build_prepared(template.clone());
        let tracker = start_tracker_actor();
        let address = test_address();

        let output_distribution = vec![OutputPair {
            address: address.clone(),
            amount: Amount::from_sat(template.coinbasevalue),
        }];

        let emission = build_sim_emission(SimShareParams {
            prepared: &prepared,
            miner_address: &address,
            share_owner: ShareOwner::Taproot(make_test_share_program(1)),
            tracker: &tracker,
            enonce1_hex: "deadbeef",
            enonce2_hex: "0000000000000001",
            nonce: 0x12345678,
            ntime: 1_700_000_500,
            job_band: None,
        })
        .expect("build emission")
        .emission;

        // Run through the real pipeline to produce the ShareBlock peers see.
        let mut store = ChainStoreHandle::default();
        store
            .expect_add_share_block_and_organise_header()
            .returning(|_| Ok(None));
        let share_block = handle_stratum_share(emission, &store)
            .await
            .expect("handle ok");

        // Reconstruct the bitcoin coinbase exactly as validate_bitcoin_payout does.
        let commitment_hash = ShareCommitment::from_share_block(&share_block).hash();
        let fields =
            parse_bitcoin_coinbase_fields(&share_block.bitcoin_coinbase).expect("parse coinbase");
        let reconstructed = build_bitcoin_coinbase_transaction(
            Version::TWO,
            &output_distribution,
            share_block.header.bitcoin_height as i64,
            fields.aux_flags,
            fields.witness_commitment.as_ref(),
            &fields.pool_signature,
            Some(commitment_hash),
            fields.nsecs,
            Some(&fields.extranonce),
        )
        .expect("reconstruct coinbase");
        assert_eq!(fields.pool_signature, POOL_SIGNATURE);
        assert_eq!(reconstructed, share_block.bitcoin_coinbase);

        let recomputed_root = compute_merkle_root_from_branches(
            reconstructed.compute_txid(),
            &share_block.template_merkle_branches,
        );

        assert_eq!(
            recomputed_root, share_block.header.bitcoin_header.merkle_root,
            "synthetic bitcoin header merkle root must match validation reconstruction"
        );
    }

    #[tokio::test]
    async fn emission_carries_commitment_and_extranonce() {
        let template = std::sync::Arc::new(test_template());
        let prepared = build_prepared(template.clone());
        let tracker = start_tracker_actor();
        let address = test_address();

        let emission = build_sim_emission(SimShareParams {
            prepared: &prepared,
            miner_address: &address,
            share_owner: ShareOwner::Taproot(make_test_share_program(1)),
            tracker: &tracker,
            enonce1_hex: "aabbccdd",
            enonce2_hex: "1122334455667788",
            nonce: 42,
            ntime: 1_700_000_600,
            job_band: None,
        })
        .expect("build emission")
        .emission;

        let commitment = emission.share_commitment;
        assert_eq!(commitment.miner_bitcoin_address, address);
        let fields =
            parse_bitcoin_coinbase_fields(&emission.bitcoin_coinbase).expect("parse coinbase");
        assert_eq!(
            fields.extranonce,
            [
                0xaa, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88
            ]
        );
        assert_eq!(emission.header.nonce, 42);
        assert_eq!(emission.header.time, 1_700_000_600);
    }

    /// The sim swarm runs Bitcoin Cash: a synthetic share built on a BCHN
    /// template for a P2PKH payout and a P2PKH share owner is the share a
    /// Bitcoin Cash miner would find there. It is owned by the cash key hash,
    /// commits to the payout, and passes the Bitcoin Cash coinbase proof,
    /// body and block size checks a peer runs.
    #[tokio::test]
    async fn bitcoin_cash_emission_passes_bitcoin_cash_share_checks() {
        use crate::config::Chain;
        use crate::pool_difficulty::MockPoolDifficulty;
        use crate::shares::validation::{DefaultShareValidator, ShareValidator};
        use bitcoin::hashes::Hash as _;

        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../bitcoindrpc/test_data/bchn-regtest-template.json"
        ))
        .expect("parse BCHN template");
        let template = std::sync::Arc::new(template);
        let payout = PayoutAddress::from(Address::p2pkh(
            bitcoin::PubkeyHash::from_byte_array([0x11; 20]),
            Network::Regtest,
        ));
        let owner = ShareOwner::CashP2pkh([0x22; 20]);
        let prepared = PreparedNotifyParamsBuilder::new(
            template.clone(),
            vec![OutputPair {
                address: payout.clone(),
                amount: Amount::from_sat(template.coinbasevalue),
            }],
            POOL_SIGNATURE,
            false,
        )
        .bits(CompactTarget::from_consensus(0x1d00ffff))
        .include_merge_mining(true)
        .build()
        .expect("prepared build");
        let tracker = start_tracker_actor();

        let emission = build_sim_emission(SimShareParams {
            prepared: &prepared,
            miner_address: &payout,
            share_owner: owner,
            tracker: &tracker,
            enonce1_hex: "01020304",
            enonce2_hex: "0000000000000007",
            nonce: 7,
            ntime: template.curtime,
            job_band: None,
        })
        .expect("build emission")
        .emission;
        assert_eq!(emission.share_commitment.miner_address, owner);
        assert_eq!(emission.share_commitment.miner_bitcoin_address, payout);

        let mut store = ChainStoreHandle::default();
        store
            .expect_add_share_block_and_organise_header()
            .returning(|_| Ok(None));
        let share_block = handle_stratum_share(emission, &store)
            .await
            .expect("handle ok");

        assert_eq!(share_block.header.miner_address, owner);
        let validator =
            DefaultShareValidator::new(MockPoolDifficulty::default()).for_chain(Chain::BitcoinCash);
        validator
            .validate_coinbase_proof(&share_block.header, &share_block.template_merkle_branches)
            .expect("coinbase proof");
        validator
            .validate_body_matches_header(&share_block)
            .expect("body matches header");
        validator
            .validate_block_size(&share_block)
            .expect("block size");
    }
}
