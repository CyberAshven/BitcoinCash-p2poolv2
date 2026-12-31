// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::shares::bch_headers::MinDifficultyMark;
use crate::shares::coinbase_proof::MAX_COINBASE_MERKLE_BRANCH_LENGTH;
use crate::stratum::sv2::ProvidedTemplate;
use crate::stratum::work::error::WorkError;
use bitcoin::block::Header;
use bitcoin::consensus::encode::VarInt;
use bitcoin::hashes::Hash;
use bitcoin::script::PushBytesBuf;
use bitcoin::{BlockHash, CompactTarget, Target, Transaction, TxMerkleNode, Txid};
use bitcoindrpc::SUPPORTED_RULES;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The largest encoding of a block's transaction count, a 9-byte
/// CompactSize. A light template does not say how many transactions the
/// node keeps for it.
const MAX_TRANSACTION_COUNT_SIZE: u64 = 9;

/// Bytes a template the pool trims for its coinbase keeps free beyond the
/// coinbase it was trimmed for: the 1,000 bytes BCHN itself leaves. The
/// window is paid again on the trimmed template's lower coinbase value, so
/// the spare keeps a second trim rare.
pub(crate) const TRIMMED_TEMPLATE_SPARE: u64 = 1_000;

/// A light template's job (`template_source = "rpc_light"`): the node kept
/// the template's transactions and gave their merkle branch instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LightJob {
    /// The node's `job_id`, which `submitblocklight` names the job by.
    pub job_id: String,
    /// The coinbase's merkle branch over the node's transactions, the
    /// template's `merkle`, in the order and byte order of
    /// `build_merkle_branches_for_template` on the same transactions.
    pub merkle_branch: Vec<TxMerkleNode>,
    /// `getmininginfo.miningblocksizelimit`, the most bytes the node fills a
    /// block it builds with. The node is assumed to keep the template's
    /// transactions within it; no other bound on their size is known.
    pub mining_block_size_limit: u64,
}

/// Transaction data in the block template
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TemplateTransaction {
    pub data: String,
    pub txid: String,
    #[serde(default)]
    pub hash: String,
    /// Indexes of earlier template transactions this one spends. BCHN omits
    /// the field: its templates are in canonical order, not dependency order.
    #[serde(default)]
    pub depends: Vec<u32>,
    pub fee: u64,
    pub sigops: u32,
    #[serde(default)]
    pub weight: u32,
}

impl TemplateTransaction {
    /// Its bytes in a block, which `data` lists in hex.
    pub(crate) fn size(&self) -> u64 {
        self.data.len() as u64 / 2
    }
}

/// Template fields shared by Bitcoin Core and BCHN. BCH has no block weight.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct BlockTemplate<T = TemplateTransaction> {
    pub version: i32,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub vbavailable: std::collections::HashMap<String, i32>,
    #[serde(default)]
    pub vbrequired: u32,
    pub previousblockhash: String,
    pub transactions: Vec<T>,
    pub coinbaseaux: HashMap<String, String>,
    pub coinbasevalue: u64,
    /// BIP 22's long polling id. Only a node that serves long polling sends
    /// it (Bitcoin Core and BCHN do, Knuth since its 1.8.0), and the pool
    /// never long-polls, so a template without it reads as an empty id.
    #[serde(default)]
    pub longpollid: String,
    pub target: String,
    pub mintime: u32,
    pub mutable: Vec<String>,
    pub noncerange: String,
    /// The block's SigChecks limit, which BCHN reports as `sigoplimit`
    /// (`sizelimit / 141`). Bitcoin Core reports its sigop cost limit here.
    pub sigoplimit: u64,
    /// The size limit of the block the template builds, in bytes. On Bitcoin
    /// Cash it is BCHN's next-block limit: a floor of 32 MB per ten-minute
    /// block (3.2 MB per one-minute block after CHIP-2025-03) that ABLA
    /// raises with no fixed maximum, so it is held in 64 bits.
    pub sizelimit: u64,
    #[serde(default)]
    pub weightlimit: u32,
    pub curtime: u32,
    pub bits: String,
    pub height: u32,
    #[serde(
        rename = "default_witness_commitment",
        skip_serializing_if = "Option::is_none"
    )]
    pub default_witness_commitment: Option<String>,
    /// Set when a Stratum V2 Template Provider sent this template: a block
    /// found on it goes back to that provider with `SubmitSolution`, or to
    /// the node over RPC once the pool has changed its transactions. Never
    /// part of a node's JSON template.
    #[serde(skip)]
    pub provided: Option<ProvidedTemplate>,
    /// Set when the node sent a light template: `transactions` is then empty
    /// and a block found on it goes back with `submitblocklight`. Never part
    /// of a node's JSON template.
    #[serde(skip)]
    pub light: Option<LightJob>,
    /// Set by P2Pool on a test network whose minimum-difficulty rule ties
    /// `bits` to the block's time, from the template's known previous block
    /// ([`Self::bound_by_min_difficulty_mark`]). Never part of a node's JSON
    /// template; `None` on mainnet.
    #[serde(skip)]
    pub min_difficulty_mark: Option<MinDifficultyMark>,
}

impl TryFrom<&TemplateTransaction> for Transaction {
    type Error = WorkError;

    fn try_from(transaction: &TemplateTransaction) -> Result<Self, Self::Error> {
        let bytes = hex::decode(&transaction.data).map_err(|error| WorkError {
            message: format!("Invalid template transaction hex: {error}"),
        })?;
        bitcoin::consensus::deserialize(&bytes).map_err(|error| WorkError {
            message: format!("Invalid template transaction: {error}"),
        })
    }
}

impl TryFrom<TemplateTransaction> for Transaction {
    type Error = WorkError;

    fn try_from(transaction: TemplateTransaction) -> Result<Self, Self::Error> {
        Transaction::try_from(&transaction)
    }
}

impl BlockTemplate {
    /// Whether `newer` differs from this template only in what the mempool
    /// changes: the transactions, what they pay, and the time.
    pub fn only_transactions_changed(&self, newer: &Self) -> bool {
        self.previousblockhash == newer.previousblockhash
            && self.bits == newer.bits
            && self.height == newer.height
            && self.version == newer.version
            && self.sizelimit == newer.sizelimit
            && self.sigoplimit == newer.sigoplimit
    }

    /// Check that every rule the template marks required (`!` prefix) is one
    /// P2Poolv2 implements (`bitcoindrpc::SUPPORTED_RULES`, the same list it
    /// declares in `getblocktemplate`).
    ///
    /// A required rule we do not know changes what a valid block looks like,
    /// so mining on the template could produce invalid blocks. Returns an
    /// error naming the unsupported rules.
    pub fn check_required_rules(&self) -> Result<(), WorkError> {
        let unsupported: Vec<&str> = self
            .rules
            .iter()
            .filter_map(|rule| rule.strip_prefix('!'))
            .filter(|rule| !SUPPORTED_RULES.contains(rule))
            .collect();
        if unsupported.is_empty() {
            Ok(())
        } else {
            Err(WorkError {
                message: format!(
                    "Block template requires unsupported rules: {}",
                    unsupported.join(", ")
                ),
            })
        }
    }

    /// The block subsidy this template's coinbase may claim: its
    /// `coinbasevalue` less the fees of the transactions it lists. Zero if
    /// the listed fees are more than the coinbase value, which a node never
    /// sends, and for a Template Provider's template: the provider does not
    /// say which part of the value is fees.
    pub fn subsidy(&self) -> u64 {
        if self.provided.is_some() {
            return 0;
        }
        let fees = self.transactions.iter().fold(0u64, |fees, transaction| {
            fees.saturating_add(transaction.fee)
        });
        self.coinbasevalue.saturating_sub(fees)
    }

    /// Decode template transactions, returning malformed node data as an error.
    pub fn decode_transactions(&self) -> Result<Vec<Transaction>, WorkError> {
        self.transactions
            .iter()
            .map(Transaction::try_from)
            .collect()
    }

    /// Bound this template's block times by `mark`: a block on it may then
    /// carry only the times its `bits` allow ([`Self::allows_ntime`]), and
    /// `curtime`, the time its jobs carry, moves to the nearest of them,
    /// never below `mintime`.
    pub fn bound_by_min_difficulty_mark(&mut self, mark: MinDifficultyMark) {
        self.curtime = mark.nearest_allowed(self.curtime).max(self.mintime);
        self.min_difficulty_mark = Some(mark);
    }

    /// Whether a block on this template may be dated `ntime` with its
    /// `bits`: always, unless a test network's minimum-difficulty rule bounds
    /// them ([`Self::bound_by_min_difficulty_mark`]).
    pub fn allows_ntime(&self, ntime: u32) -> bool {
        self.min_difficulty_mark
            .is_none_or(|mark| mark.allows(ntime))
    }

    /// This template, bounded by ASERT's mark
    /// ([`MinDifficultyMark::Until`]), as a block dated after the mark must
    /// be: `bits`, the nBits a test network's minimum-difficulty rule then
    /// requires, with their target, and `mintime` and `curtime` moved to at
    /// least the second after the mark. The transactions, the coinbase value
    /// and every other field stay. `None` for a template without ASERT's
    /// mark, or whose nBits are already `bits`.
    ///
    /// A block found on it goes to the node over RPC, never back to a
    /// Template Provider ([`ProvidedTemplate::changed`]): `SubmitSolution`
    /// carries no nBits, so the provider would rebuild the block with
    /// ASERT's.
    pub fn past_min_difficulty_mark(&self, bits: CompactTarget) -> Option<Self> {
        let Some(MinDifficultyMark::Until(mark)) = self.min_difficulty_mark else {
            return None;
        };
        if CompactTarget::from_unprefixed_hex(&self.bits).ok() == Some(bits) {
            return None;
        }
        let mut variant = self.clone();
        variant.bits = format!("{:08x}", bits.to_consensus());
        variant.target = hex::encode(Target::from_compact(bits).to_be_bytes());
        variant.mintime = variant.mintime.max(mark.saturating_add(1));
        variant.provided = self.provided.as_ref().map(ProvidedTemplate::changed);
        variant.bound_by_min_difficulty_mark(MinDifficultyMark::After(mark));
        Some(variant)
    }

    /// Check BCH template data before computing merkle branches or issuing jobs.
    /// CTOR is checked in displayed transaction ID order; the coinbase is separate.
    /// A light template lists no transactions, and its merkle branch is no
    /// longer than a share's coinbase proof may be.
    pub fn validate_bch(&self) -> Result<(), WorkError> {
        let invalid = |message: &str| WorkError {
            message: format!("Invalid BCH template: {message}"),
        };
        self.previousblockhash
            .parse::<BlockHash>()
            .map_err(|_| invalid("invalid previous block hash"))?;
        let bits = u32::from_str_radix(&self.bits, 16)
            .map(CompactTarget::from_consensus)
            .map_err(|_| invalid("invalid compact target"))?;
        let target = Target::from_compact(bits);
        let target_bytes: [u8; 32] = hex::decode(&self.target)
            .map_err(|_| invalid("invalid target hex"))?
            .try_into()
            .map_err(|_| invalid("target must be 32 bytes"))?;
        if self.bits.len() != 8
            || target == Target::ZERO
            || bits.to_consensus() & 0x00800000 != 0
            || target.to_compact_lossy() != bits
            || target.to_be_bytes() != target_bytes
        {
            return Err(invalid("target and compact bits disagree or are invalid"));
        }
        if self.curtime < self.mintime || self.sizelimit < 81 || self.sigoplimit == 0 {
            return Err(invalid("invalid timestamp or block limits"));
        }
        if self.coinbasevalue > bitcoin::Amount::MAX_MONEY.to_sat() {
            return Err(invalid("coinbase value exceeds maximum money"));
        }
        if self.default_witness_commitment.is_some()
            || self.weightlimit != 0
            || self.rules.iter().any(|rule| {
                matches!(
                    rule.trim_start_matches('!'),
                    "segwit" | "signet" | "taproot"
                )
            })
        {
            return Err(invalid("Bitcoin-only consensus fields"));
        }
        if let Some(light) = &self.light {
            if !self.transactions.is_empty() {
                return Err(invalid("light template lists transactions"));
            }
            if light.merkle_branch.len() > MAX_COINBASE_MERKLE_BRANCH_LENGTH {
                return Err(invalid("light template merkle branch is too long"));
            }
        }
        let mut previous_txid: Option<Txid> = None;
        let mut transaction_bytes = 0usize;
        for template_transaction in &self.transactions {
            let transaction = Transaction::try_from(template_transaction)?;
            let txid = transaction.compute_txid();
            if template_transaction.txid.parse::<Txid>().ok() != Some(txid)
                || (!template_transaction.hash.is_empty()
                    && template_transaction.hash.parse::<Txid>().ok() != Some(txid))
            {
                return Err(invalid("transaction ID does not match its bytes"));
            }
            if transaction.is_coinbase()
                || transaction
                    .input
                    .iter()
                    .any(|input| !input.witness.is_empty())
            {
                return Err(invalid(
                    "coinbase or witness transaction in transaction list",
                ));
            }
            if previous_txid.is_some_and(|previous| {
                previous
                    .as_byte_array()
                    .iter()
                    .rev()
                    .cmp(txid.as_byte_array().iter().rev())
                    != std::cmp::Ordering::Less
            }) {
                return Err(invalid("transactions are not in strict CTOR order"));
            }
            transaction_bytes = transaction_bytes
                .checked_add(bitcoin::consensus::serialize(&transaction).len())
                .ok_or_else(|| invalid("transaction size overflow"))?;
            previous_txid = Some(txid);
        }
        if (transaction_bytes as u64).saturating_add(81) > self.sizelimit {
            return Err(invalid("transactions exceed node block size limit"));
        }
        Ok(())
    }

    /// The size of a block on this template with `coinbase`: the header,
    /// the transaction count, the coinbase and the template's transactions.
    /// `None` past `u64::MAX`.
    fn bch_block_size(&self, coinbase: &Transaction) -> Option<u64> {
        let prefix_size = Header::SIZE as u64
            + VarInt(self.transactions.len() as u64 + 1).size() as u64
            + coinbase.total_size() as u64;
        self.transactions
            .iter()
            .try_fold(prefix_size, |size, transaction| {
                size.checked_add(transaction.size())
            })
    }

    /// How many bytes a block on this template with `coinbase`, and
    /// `growth` bytes more for a miner's own larger one, is over the block
    /// size limit, or `None` when it fits. A light template and a Template
    /// Provider's template are never trimmed, so they report `None` and are
    /// left to [`Self::validate_bch_block_size`].
    pub(crate) fn bch_block_excess(&self, coinbase: &Transaction, growth: u64) -> Option<u64> {
        if self.light.is_some() || self.provided.is_some() {
            return None;
        }
        let size = self
            .bch_block_size(coinbase)
            .and_then(|size| size.checked_add(growth))
            .unwrap_or(u64::MAX);
        (size > self.sizelimit).then(|| size - self.sizelimit)
    }

    /// This template without its cheapest transactions, enough of them that
    /// a block on it is at least `bytes` smaller, or `None` when even every
    /// transaction is not enough.
    ///
    /// BCHN fills its template up to `-percentblockmaxsize` of the block
    /// size limit and leaves only 1,000 bytes for the coinbase; a pool
    /// coinbase paying many miners can be larger. The pool then makes room
    /// itself rather than ask the operator to leave part of every block
    /// empty. It drops the transaction with the lowest fee per byte among
    /// those no other template transaction spends, and repeats, so a kept
    /// transaction never loses the parent it spends. BCHN's template is in
    /// canonical (txid) order, not dependency order, and omits `depends`, so
    /// the parents come from each transaction's inputs. The kept
    /// transactions keep their order, `depends` is renumbered, and the
    /// coinbase value loses the dropped fees.
    ///
    /// A light template lists no transactions and a Template Provider's
    /// template is the provider's to change, so neither is trimmed.
    ///
    /// The coinbase value loses the fees the node reports, so a node whose
    /// fees do not add up would make the coinbase claim fees no longer in
    /// the block. A template whose fees are more than its coinbase value is
    /// therefore never trimmed.
    pub(crate) fn without_cheapest_transactions(&self, bytes: u64) -> Option<BlockTemplate> {
        let cheapest = self.cheapest_first()?;
        let (mut freed, mut count) = (0u64, 0usize);
        while freed < bytes {
            freed = freed.saturating_add(self.transactions[*cheapest.get(count)?].size());
            count += 1;
        }
        Some(self.without_transactions(&cheapest[..count]))
    }

    /// The order this template's transactions make room in, as indexes into
    /// them: first the one with the lowest fee per byte among those no other
    /// transaction spends, then the same of the rest, and so on. Dropping
    /// the first few therefore never keeps a transaction without the parent
    /// it spends. `None` for a template that is never trimmed
    /// ([`Self::without_cheapest_transactions`]).
    pub(crate) fn cheapest_first(&self) -> Option<Vec<usize>> {
        if self.light.is_some() || self.provided.is_some() {
            return None;
        }
        let total_fees = self
            .transactions
            .iter()
            .try_fold(0u64, |total, transaction| {
                total.checked_add(transaction.fee)
            })?;
        if total_fees > self.coinbasevalue {
            return None;
        }
        let count = self.transactions.len();
        let index_of: HashMap<Txid, usize> = self
            .transactions
            .iter()
            .enumerate()
            .filter_map(|(index, transaction)| {
                transaction
                    .txid
                    .parse::<Txid>()
                    .ok()
                    .map(|txid| (txid, index))
            })
            .collect();
        let mut parents: Vec<Vec<usize>> = Vec::with_capacity(count);
        let mut children = vec![0usize; count];
        for (index, template_transaction) in self.transactions.iter().enumerate() {
            let transaction = Transaction::try_from(template_transaction).ok()?;
            let mut spent: Vec<usize> = transaction
                .input
                .iter()
                .filter_map(|input| index_of.get(&input.previous_output.txid).copied())
                .filter(|parent| *parent != index)
                .collect();
            spent.sort_unstable();
            spent.dedup();
            for parent in &spent {
                children[*parent] += 1;
            }
            parents.push(spent);
        }

        let leaf = |index: usize| {
            let transaction = &self.transactions[index];
            CheapestFirst::new(index, transaction.fee, transaction.size())
        };
        let mut leaves: std::collections::BinaryHeap<CheapestFirst> = (0..count)
            .filter(|index| children[*index] == 0)
            .map(leaf)
            .collect();
        let mut cheapest = Vec::with_capacity(count);
        while let Some(CheapestFirst { index, .. }) = leaves.pop() {
            cheapest.push(index);
            for parent in &parents[index] {
                children[*parent] -= 1;
                if children[*parent] == 0 {
                    leaves.push(leaf(*parent));
                }
            }
        }
        Some(cheapest)
    }

    /// This template without the transactions at the indexes `dropped`,
    /// the first few of [`Self::cheapest_first`]. The others keep their
    /// order, `depends` is renumbered, and the coinbase value loses the
    /// dropped fees.
    pub(crate) fn without_transactions(&self, dropped: &[usize]) -> BlockTemplate {
        let mut is_dropped = vec![false; self.transactions.len()];
        let mut trimmed = self.clone();
        for index in dropped {
            is_dropped[*index] = true;
            let fee = self.transactions[*index].fee;
            trimmed.coinbasevalue = trimmed.coinbasevalue.saturating_sub(fee);
        }
        let mut new_position = vec![0u32; is_dropped.len()];
        let mut kept = 0u32;
        for (position, is_dropped) in new_position.iter_mut().zip(&is_dropped) {
            if !is_dropped {
                kept += 1;
                *position = kept;
            }
        }
        let mut is_kept = is_dropped.iter().map(|is_dropped| !is_dropped);
        trimmed
            .transactions
            .retain(|_| is_kept.next().unwrap_or(true));
        for transaction in &mut trimmed.transactions {
            transaction.depends = transaction
                .depends
                .iter()
                .filter_map(|depend| {
                    let old = usize::try_from(*depend).ok()?.checked_sub(1)?;
                    new_position.get(old).copied().filter(|new| *new != 0)
                })
                .collect();
        }
        trimmed
    }

    /// Check the final size of an already validated BCH template with its coinbase.
    /// A light template is checked with the node's mining size limit in place
    /// of its transactions' bytes ([`LightJob::validate_block_size`]).
    pub(crate) fn validate_bch_block_size(&self, coinbase: &Transaction) -> Result<(), WorkError> {
        if let Some(light) = &self.light {
            return light.validate_block_size(self.sizelimit, coinbase);
        }
        let block_size = self.bch_block_size(coinbase);
        if block_size.is_none_or(|size| size > self.sizelimit) {
            let size = block_size
                .map_or_else(|| "more than u64::MAX".to_string(), |size| size.to_string());
            return Err(WorkError {
                message: format!(
                    "BCH block of {size} bytes including its {}-byte coinbase exceeds the block \
                     size limit of {} bytes",
                    coinbase.total_size(),
                    self.sizelimit
                ),
            });
        }
        Ok(())
    }
}

/// A template transaction ordered so a max-heap pops the lowest fee per byte
/// first, and of equal rates the latest in the template, so the order is the
/// same on every run.
#[derive(Debug, PartialEq, Eq)]
struct CheapestFirst {
    index: usize,
    fee: u64,
    size: u64,
}

impl CheapestFirst {
    fn new(index: usize, fee: u64, size: u64) -> Self {
        Self { index, fee, size }
    }
}

impl Ord for CheapestFirst {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // fee/size < other.fee/other.size, compared without division.
        let rate = u128::from(self.fee) * u128::from(other.size.max(1));
        let other_rate = u128::from(other.fee) * u128::from(self.size.max(1));
        other_rate
            .cmp(&rate)
            .then_with(|| self.index.cmp(&other.index))
    }
}

impl PartialOrd for CheapestFirst {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl LightJob {
    /// Check that a block on this job fits `size_limit` with `coinbase`.
    ///
    /// Its transactions' bytes are not known, only that the node keeps them
    /// within `mining_block_size_limit`. The block fits whatever they are
    /// when the header, the largest transaction count, the coinbase and that
    /// limit together do.
    fn validate_block_size(
        &self,
        size_limit: u64,
        coinbase: &Transaction,
    ) -> Result<(), WorkError> {
        let block_size_bound =
            (Header::SIZE as u64 + MAX_TRANSACTION_COUNT_SIZE + coinbase.total_size() as u64)
                .checked_add(self.mining_block_size_limit);
        if block_size_bound.is_none_or(|bound| bound > size_limit) {
            let bound = block_size_bound.map_or_else(
                || "more than u64::MAX".to_string(),
                |bound| bound.to_string(),
            );
            return Err(WorkError {
                message: format!(
                    "BCH block of up to {bound} bytes, with its {}-byte coinbase and the node's \
                     mining size limit of {} bytes for the light template's transactions, \
                     exceeds the block size limit of {size_limit} bytes. Lower the node's \
                     -blockmaxsize (or equivalent) so its light templates leave room for the \
                     pool's coinbase",
                    coinbase.total_size(),
                    self.mining_block_size_limit
                ),
            });
        }
        Ok(())
    }
}

/// Extract flags from template coinbaseaux and convert to PushBytesBuf.
/// If flags are empty or absent, use a single byte with value 0.
pub(crate) fn parse_flags(flags: Option<String>) -> Result<PushBytesBuf, WorkError> {
    match flags {
        Some(flags) if flags.is_empty() => Ok(PushBytesBuf::from(&[0u8])),
        Some(flags) => {
            let decoded = hex::decode(&flags).map_err(|error| WorkError {
                message: format!("Invalid hex in coinbaseaux flags '{flags}': {error}"),
            })?;
            PushBytesBuf::try_from(decoded).map_err(|error| WorkError {
                message: format!("Coinbaseaux flags too large: {error}"),
            })
        }
        None => Ok(PushBytesBuf::from(&[0u8])),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{bch_template_transaction, test_coinbase_transaction};
    use bitcoin::consensus::serialize;

    const BCHN_TEMPLATE: &str =
        include_str!("../../../../bitcoindrpc/test_data/bchn-regtest-template.json");

    #[test]
    fn the_subsidy_is_the_coinbase_value_less_the_listed_fees() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions.clear();
        template.coinbasevalue = 312_500_000;
        assert_eq!(template.subsidy(), 312_500_000);

        let mut first = bch_template_transaction(1);
        first.fee = 1_000;
        let mut second = bch_template_transaction(2);
        second.fee = 2_500;
        template.transactions = vec![first, second];
        template.coinbasevalue = 312_503_500;
        assert_eq!(template.subsidy(), 312_500_000);

        // Fees one satoshi over the coinbase value leave no subsidy, never
        // a wrapped one.
        template.coinbasevalue = 3_499;
        assert_eq!(template.subsidy(), 0);
        template.coinbasevalue = 3_500;
        assert_eq!(template.subsidy(), 0);
        template.coinbasevalue = 3_501;
        assert_eq!(template.subsidy(), 1);
    }

    #[test]
    fn bchn_template_without_bitcoin_fields_is_valid() {
        let template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.validate_bch().unwrap();
        assert_eq!(template.sizelimit, 32_000_000);
        assert_eq!(template.weightlimit, 0);
    }

    #[test]
    fn a_template_with_other_transactions_changed_only_in_them() {
        let template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mut newer = template.clone();
        newer.transactions.push(bch_template_transaction(1));
        newer.coinbasevalue += 1_000;
        newer.curtime += 10;
        assert!(template.only_transactions_changed(&newer));
    }

    #[test]
    fn a_template_of_another_block_changed_in_more_than_its_transactions() {
        let template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let only_transactions = |change: fn(&mut BlockTemplate)| {
            let mut newer = template.clone();
            change(&mut newer);
            template.only_transactions_changed(&newer)
        };
        assert!(!only_transactions(
            |newer| newer.previousblockhash = "00".repeat(32)
        ));
        assert!(!only_transactions(
            |newer| newer.bits = "1d00ffff".to_string()
        ));
        assert!(!only_transactions(|newer| newer.height += 1));
        assert!(!only_transactions(|newer| newer.version += 1));
        assert!(!only_transactions(|newer| newer.sizelimit += 1));
        assert!(!only_transactions(|newer| newer.sigoplimit += 1));
    }

    /// A node's template carries no mark, so it allows any time, as on
    /// mainnet.
    #[test]
    fn a_template_without_a_mark_allows_any_time() {
        let template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        assert_eq!(template.min_difficulty_mark, None);
        assert!(template.allows_ntime(0));
        assert!(template.allows_ntime(u32::MAX));
    }

    /// A template with ASERT's bits whose time is past its mark is moved
    /// back to the mark, which it then allows, and not a second later.
    #[test]
    fn a_template_with_asert_bits_is_moved_back_to_its_mark() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mark = template.curtime - 5;
        template.bound_by_min_difficulty_mark(MinDifficultyMark::Until(mark));
        assert_eq!(template.curtime, mark);
        assert!(template.allows_ntime(mark));
        assert!(!template.allows_ntime(mark + 1));
        template.validate_bch().unwrap();
    }

    /// A template with the limit's bits whose time is not past its mark is
    /// moved to the second after it, which it then allows, and not the mark.
    #[test]
    fn a_template_with_the_limits_bits_is_moved_past_its_mark() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mark = template.curtime;
        template.bound_by_min_difficulty_mark(MinDifficultyMark::After(mark));
        assert_eq!(template.curtime, mark + 1);
        assert!(!template.allows_ntime(mark));
        assert!(template.allows_ntime(mark + 1));
    }

    /// A mark below `mintime` cannot move `curtime` below it: no time is
    /// then allowed, and every share on the template is refused.
    #[test]
    fn a_mark_never_moves_curtime_below_mintime() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mark = template.mintime - 1;
        template.bound_by_min_difficulty_mark(MinDifficultyMark::Until(mark));
        assert_eq!(template.curtime, template.mintime);
        assert!(!template.allows_ntime(template.curtime));
    }

    /// Past ASERT's mark the template becomes the limit's: its bits and
    /// target change, its times move past the mark, and its transactions,
    /// coinbase value, height, previous block and version stay. It is a
    /// valid template the limit's mark allows.
    #[test]
    fn a_template_past_asert_mark_takes_the_limits_bits_and_nothing_else() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions = vec![bch_template_transaction(1)];
        let mark = template.curtime + 30;
        template.bound_by_min_difficulty_mark(MinDifficultyMark::Until(mark));
        let limit = CompactTarget::from_consensus(0x1d00ffff);

        let variant = template.past_min_difficulty_mark(limit).unwrap();

        assert_eq!(variant.bits, "1d00ffff");
        assert_eq!(
            variant.target,
            "00000000ffff0000000000000000000000000000000000000000000000000000"
        );
        assert_eq!(variant.curtime, mark + 1);
        assert_eq!(variant.mintime, mark + 1);
        assert_eq!(
            variant.min_difficulty_mark,
            Some(MinDifficultyMark::After(mark))
        );
        assert!(variant.allows_ntime(mark + 1));
        assert!(!variant.allows_ntime(mark));
        assert_eq!(
            serde_json::to_value(&variant.transactions).unwrap(),
            serde_json::to_value(&template.transactions).unwrap()
        );
        assert_eq!(variant.coinbasevalue, template.coinbasevalue);
        assert_eq!(variant.coinbaseaux, template.coinbaseaux);
        assert_eq!(variant.previousblockhash, template.previousblockhash);
        assert_eq!(variant.height, template.height);
        assert_eq!(variant.version, template.version);
        assert_eq!(variant.sizelimit, template.sizelimit);
        assert_eq!(variant.sigoplimit, template.sigoplimit);
        variant.validate_bch().unwrap();
    }

    /// Only ASERT's mark leads to a variant: a template without a mark, as
    /// every mainnet and regtest template is, a template already the
    /// limit's, and one whose bits are already the ones asked for get none.
    #[test]
    fn only_a_template_with_asert_mark_has_a_variant() {
        let limit = CompactTarget::from_consensus(0x1d00ffff);
        let unmarked: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        assert!(unmarked.past_min_difficulty_mark(limit).is_none());

        let mut after = unmarked.clone();
        after.bound_by_min_difficulty_mark(MinDifficultyMark::After(after.curtime));
        assert!(after.past_min_difficulty_mark(limit).is_none());

        let mut same_bits = unmarked.clone();
        same_bits.bound_by_min_difficulty_mark(MinDifficultyMark::Until(same_bits.curtime));
        let own_bits = CompactTarget::from_unprefixed_hex(&same_bits.bits).unwrap();
        assert!(same_bits.past_min_difficulty_mark(own_bits).is_none());
    }

    /// ABLA has no fixed maximum, so a limit past 32 bits must parse and hold.
    #[test]
    fn bchn_size_limit_above_four_gigabytes_is_kept() {
        let mut json: serde_json::Value = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let size_limit: u64 = 8_000_000_000;
        json["sizelimit"] = size_limit.into();
        json["sigoplimit"] = (size_limit / 141).into();
        let template: BlockTemplate = serde_json::from_value(json).unwrap();
        template.validate_bch().unwrap();
        assert_eq!(template.sizelimit, size_limit);
        assert_eq!(template.sigoplimit, size_limit / 141);
        template
            .validate_bch_block_size(&test_coinbase_transaction(1))
            .unwrap();
    }

    #[test]
    fn bch_rejects_mismatched_target() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.target = "00".repeat(32);
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("target")
        );
    }

    #[test]
    fn bch_rejects_coinbase_value_above_maximum_money() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.coinbasevalue = bitcoin::Amount::MAX_MONEY.to_sat() + 1;
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("maximum money")
        );
    }

    #[test]
    fn bch_rejects_witness_commitment() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.default_witness_commitment = Some("6a24aa21a9ed".into());
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("Bitcoin-only")
        );
    }

    #[test]
    fn bch_rejects_transaction_id_mismatch() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mut transaction = bch_template_transaction(1);
        transaction.txid = "00".repeat(32);
        template.transactions.push(transaction);
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("transaction ID")
        );
    }

    #[test]
    fn bch_rejects_witness_transactions() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let mut transaction = bch_template_transaction(1);
        let mut decoded = Transaction::try_from(&transaction).unwrap();
        decoded.input[0].witness.push([1u8]);
        transaction.data = bitcoin::consensus::encode::serialize_hex(&decoded);
        template.transactions.push(transaction);
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("witness transaction")
        );
    }

    #[test]
    fn bch_rejects_duplicate_transaction_ids() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let transaction = bch_template_transaction(1);
        template.transactions = vec![transaction.clone(), transaction];
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("CTOR")
        );
    }

    #[test]
    fn bch_uses_display_order_for_ctor_and_rejects_reversed_order() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions = vec![bch_template_transaction(1), bch_template_transaction(2)];
        template
            .transactions
            .sort_by(|left, right| left.txid.cmp(&right.txid));
        template.validate_bch().unwrap();
        template.transactions.reverse();
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("CTOR")
        );
    }

    #[test]
    fn bch_rejects_transactions_over_node_size_limit() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions.push(bch_template_transaction(1));
        template.sizelimit = 81;
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("block size limit")
        );
    }

    #[test]
    fn bch_block_size_accepts_the_exact_limit_and_rejects_one_byte_less() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions = vec![bch_template_transaction(1)];
        let coinbase = test_coinbase_transaction(1);
        let transactions = vec![
            coinbase.clone(),
            Transaction::try_from(&template.transactions[0]).unwrap(),
        ];
        template.sizelimit = (Header::SIZE + serialize(&transactions).len()) as u64;
        template.validate_bch().unwrap();
        template.validate_bch_block_size(&coinbase).unwrap();
        template.sizelimit -= 1;
        assert!(template.validate_bch_block_size(&coinbase).is_err());
    }

    #[test]
    fn bch_block_size_counts_the_compact_size_transaction_prefix() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        let transaction = bch_template_transaction(1);
        let decoded = Transaction::try_from(&transaction).unwrap();
        template.transactions = vec![transaction; 252];
        let coinbase = test_coinbase_transaction(1);
        let mut transactions = vec![decoded; 253];
        transactions[0] = coinbase.clone();
        template.sizelimit = (Header::SIZE + serialize(&transactions).len()) as u64;
        template.validate_bch_block_size(&coinbase).unwrap();
        template.sizelimit -= 1;
        assert!(template.validate_bch_block_size(&coinbase).is_err());
    }

    /// A light block fits when the header, a 9-byte transaction count, the
    /// coinbase and the node's mining size limit together do.
    #[test]
    fn bch_light_block_size_accepts_the_bound_and_rejects_one_byte_less() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.light = Some(LightJob {
            job_id: "ec631dfd0a785808f1341c9c6596d8bd25c3e13a".to_string(),
            merkle_branch: vec![TxMerkleNode::all_zeros()],
            mining_block_size_limit: 16_000_000,
        });
        let coinbase = test_coinbase_transaction(1);
        template.sizelimit = (Header::SIZE + 9 + coinbase.total_size()) as u64 + 16_000_000;
        template.validate_bch().unwrap();
        template.validate_bch_block_size(&coinbase).unwrap();
        template.sizelimit -= 1;
        let error = template.validate_bch_block_size(&coinbase).unwrap_err();
        assert!(error.message.contains("-blockmaxsize"), "{}", error.message);
    }

    #[test]
    fn bch_rejects_a_light_merkle_branch_longer_than_a_coinbase_proof() {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.light = Some(LightJob {
            job_id: "ec631dfd0a785808f1341c9c6596d8bd25c3e13a".to_string(),
            merkle_branch: vec![TxMerkleNode::all_zeros(); MAX_COINBASE_MERKLE_BRANCH_LENGTH + 1],
            mining_block_size_limit: 16_000_000,
        });
        assert!(
            template
                .validate_bch()
                .unwrap_err()
                .message
                .contains("merkle branch")
        );
    }

    /// `transaction` with `fee`.
    fn paying(mut transaction: TemplateTransaction, fee: u64) -> TemplateTransaction {
        transaction.fee = fee;
        transaction
    }

    /// A template transaction like `bch_template_transaction(index)` that
    /// spends output 0 of `parent`.
    fn spending(parent: &TemplateTransaction, index: u32, fee: u64) -> TemplateTransaction {
        let mut transaction = Transaction::try_from(&bch_template_transaction(index)).unwrap();
        transaction.input[0].previous_output = bitcoin::OutPoint {
            txid: parent.txid.parse().unwrap(),
            vout: 0,
        };
        let txid = transaction.compute_txid().to_string();
        TemplateTransaction {
            data: bitcoin::consensus::encode::serialize_hex(&transaction),
            txid: txid.clone(),
            hash: txid,
            depends: Vec::new(),
            fee,
            sigops: 0,
            weight: 0,
        }
    }

    fn template_with(transactions: Vec<TemplateTransaction>) -> BlockTemplate {
        let mut template: BlockTemplate = serde_json::from_str(BCHN_TEMPLATE).unwrap();
        template.transactions = transactions;
        template
    }

    fn txids(template: &BlockTemplate) -> Vec<&str> {
        template
            .transactions
            .iter()
            .map(|transaction| transaction.txid.as_str())
            .collect()
    }

    /// The excess is the bytes past the limit: none at the exact limit, one
    /// a byte below it.
    #[test]
    fn bch_block_excess_is_none_at_the_limit_and_one_a_byte_below() {
        let mut template = template_with(vec![bch_template_transaction(1)]);
        let coinbase = test_coinbase_transaction(1);
        template.sizelimit = template.bch_block_size(&coinbase).unwrap();
        assert_eq!(template.bch_block_excess(&coinbase, 0), None);
        template.sizelimit -= 1;
        assert_eq!(template.bch_block_excess(&coinbase, 0), Some(1));
    }

    /// The growth of a miner's own coinbase counts like the coinbase's own
    /// bytes: none over with exactly that much room left, one a byte below.
    #[test]
    fn bch_block_excess_counts_the_growth_to_the_byte() {
        let mut template = template_with(vec![bch_template_transaction(1)]);
        let coinbase = test_coinbase_transaction(1);
        template.sizelimit = template.bch_block_size(&coinbase).unwrap() + 128;
        assert_eq!(template.bch_block_excess(&coinbase, 128), None);
        assert_eq!(template.bch_block_excess(&coinbase, 129), Some(1));
        template.sizelimit -= 1;
        assert_eq!(template.bch_block_excess(&coinbase, 128), Some(1));
    }

    /// Freeing exactly one transaction's bytes drops only the cheapest per
    /// byte; one byte more drops the next cheapest too. The kept ones keep
    /// their order and the coinbase value loses the dropped fees.
    #[test]
    fn trimming_drops_the_cheapest_transactions_by_the_byte() {
        let first = paying(bch_template_transaction(1), 300);
        let second = paying(bch_template_transaction(2), 100);
        let third = paying(bch_template_transaction(3), 200);
        let size = first.data.len() as u64 / 2;
        let template = template_with(vec![first.clone(), second.clone(), third.clone()]);

        let trimmed = template.without_cheapest_transactions(size).unwrap();
        assert_eq!(txids(&trimmed), vec![&first.txid, &third.txid]);
        assert_eq!(trimmed.coinbasevalue, template.coinbasevalue - 100);

        let trimmed = template.without_cheapest_transactions(size + 1).unwrap();
        assert_eq!(txids(&trimmed), vec![&first.txid]);
        assert_eq!(trimmed.coinbasevalue, template.coinbasevalue - 300);
    }

    /// Nothing to free drops nothing.
    #[test]
    fn trimming_zero_bytes_keeps_every_transaction() {
        let template = template_with(vec![paying(bch_template_transaction(1), 5)]);
        let trimmed = template.without_cheapest_transactions(0).unwrap();
        assert_eq!(txids(&trimmed), txids(&template));
        assert_eq!(trimmed.coinbasevalue, template.coinbasevalue);
    }

    /// A parent is never dropped while a kept transaction spends it, even
    /// when it pays the least: the cheapest transaction nothing spends goes
    /// first, and the parent only after its child.
    #[test]
    fn trimming_keeps_a_parent_while_its_child_stays() {
        let parent = paying(bch_template_transaction(1), 0);
        let child = spending(&parent, 2, 1_000);
        let other = paying(bch_template_transaction(3), 50);
        let size = parent.data.len() as u64 / 2;
        let template = template_with(vec![child.clone(), other.clone(), parent.clone()]);

        let trimmed = template.without_cheapest_transactions(size).unwrap();
        assert_eq!(txids(&trimmed), vec![&child.txid, &parent.txid]);

        let trimmed = template
            .without_cheapest_transactions(2 * size + 1)
            .unwrap();
        assert!(trimmed.transactions.is_empty());
        assert_eq!(trimmed.coinbasevalue, template.coinbasevalue - 1_050);
    }

    /// A kept transaction's `depends` names its parent's new position.
    #[test]
    fn trimming_renumbers_depends() {
        let cheap = paying(bch_template_transaction(1), 0);
        let parent = paying(bch_template_transaction(2), 500);
        let mut child = spending(&parent, 3, 500);
        child.depends = vec![2];
        let size = cheap.data.len() as u64 / 2;
        let template = template_with(vec![cheap, parent.clone(), child.clone()]);

        let trimmed = template.without_cheapest_transactions(size).unwrap();
        assert_eq!(txids(&trimmed), vec![&parent.txid, &child.txid]);
        assert_eq!(trimmed.transactions[1].depends, vec![1]);
    }

    /// Every transaction is not enough: one byte more than they all hold
    /// cannot be freed, their exact total can.
    #[test]
    fn trimming_more_than_every_transaction_holds_gives_up() {
        let template = template_with(vec![
            paying(bch_template_transaction(1), 1),
            paying(bch_template_transaction(2), 2),
        ]);
        let total: u64 = template
            .transactions
            .iter()
            .map(|transaction| transaction.data.len() as u64 / 2)
            .sum();
        assert!(template.without_cheapest_transactions(total).is_some());
        assert!(template.without_cheapest_transactions(total + 1).is_none());
    }

    /// Fees that add up to more than the coinbase value are the node's
    /// error: nothing is trimmed, even when the dropped fee alone would fit.
    #[test]
    fn trimming_refuses_fees_above_the_coinbase_value() {
        let mut template = template_with(vec![
            paying(bch_template_transaction(1), 10),
            paying(bch_template_transaction(2), 1_000),
        ]);
        template.coinbasevalue = 1_009;
        assert!(template.without_cheapest_transactions(1).is_none());
        template.coinbasevalue = 1_010;
        assert_eq!(
            template
                .without_cheapest_transactions(1)
                .unwrap()
                .coinbasevalue,
            1_000
        );
    }

    /// A Template Provider lists no fees, so its coinbase value says nothing
    /// about the subsidy, and none of its transactions is dropped.
    #[test]
    fn a_providers_template_tells_no_subsidy_and_is_never_trimmed() {
        let mut template = template_with(vec![paying(bch_template_transaction(1), 0)]);
        template.sizelimit = 81;
        let coinbase = test_coinbase_transaction(1);
        assert_eq!(template.subsidy(), template.coinbasevalue);
        assert!(template.bch_block_excess(&coinbase, 0).is_some());
        template.provided = Some(ProvidedTemplate::disconnected());
        assert_eq!(template.subsidy(), 0);
        assert_eq!(template.bch_block_excess(&coinbase, 0), None);
        assert!(template.without_cheapest_transactions(0).is_none());
    }

    /// A light template lists no transactions to drop and is never trimmed.
    #[test]
    fn a_light_template_is_never_trimmed() {
        let mut template = template_with(Vec::new());
        template.light = Some(LightJob {
            job_id: "ec631dfd0a785808f1341c9c6596d8bd25c3e13a".to_string(),
            merkle_branch: vec![TxMerkleNode::all_zeros()],
            mining_block_size_limit: 16_000_000,
        });
        let coinbase = test_coinbase_transaction(1);
        template.sizelimit = 81;
        assert_eq!(template.bch_block_excess(&coinbase, 0), None);
        assert!(template.without_cheapest_transactions(0).is_none());
    }

    #[test]
    fn malformed_template_hex_returns_an_error() {
        let mut transaction = bch_template_transaction(1);
        transaction.data = "invalid".into();
        assert!(Transaction::try_from(transaction).is_err());
    }

    #[test]
    fn malformed_template_transaction_returns_an_error() {
        let mut transaction = bch_template_transaction(1);
        transaction.data = "00".into();
        assert!(Transaction::try_from(transaction).is_err());
    }

    #[test]
    fn test_parse_flags() {
        let flags = parse_flags(Some(String::from(""))).unwrap();
        assert_eq!(flags.as_bytes(), &[0u8]);

        let flags = parse_flags(None).unwrap();
        assert_eq!(flags.as_bytes(), &[0u8]);

        let flags = parse_flags(Some(String::from("deadbeef"))).unwrap();
        assert_eq!(flags.as_bytes(), &[0xde, 0xad, 0xbe, 0xef]);
    }

    #[test]
    fn test_parse_flags_invalid_hex_returns_error() {
        let result = parse_flags(Some(String::from("not_valid_hex")));
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .message
                .contains("Invalid hex in coinbaseaux flags")
        );
    }

    #[test]
    fn test_template_transaction_conversion() {
        let tx_data = TemplateTransaction {
            data: "02000000000101d6c83b002c07d56399a5e0c887ddc7b74071b301a3ffa630c15754c63d8bee750000000000fdffffff02ac78f62901000000160014aecdd0cfae0829ee25e172cc8a94b2aa702869a040420f0000000000160014230a8d012b7cfce1a3118c617d6c50ce9f7482d602473044022037aede936712b0e32aaeba0413833f66929b1bff3726414294b1b140cc93595402204aa43cce61d2c8a9e8131aa335d884212bc2d63f74fea0c13c8ade3640f4b291012103555f1c1815b0a5a5ce7eeac3b7da8923e2c440ed94fc40e9d2685ed45f5335b5bb030000".to_string(),
            txid: "74d7b9bf9f51dd7447e117b6a835a20b6f7d5d807285d1435da37574563ca525".to_string(),
            hash: "000002d6ed0236ae93ae9affa9d02f7a4ebf21430a202a86a7ef4ae4f95bad00".to_string(),
            depends: vec![],
            fee: 5000,
            sigops: 4,
            weight: 892,
        };

        let bitcoin_tx = Transaction::try_from(tx_data).unwrap();
        assert_eq!(
            bitcoin_tx.compute_txid().to_string(),
            "74d7b9bf9f51dd7447e117b6a835a20b6f7d5d807285d1435da37574563ca525"
        );
    }

    #[test]
    fn test_load_transactions_from_json() {
        // Load the test JSON file
        let json_content = include_str!(
            "../../../../p2poolv2_tests/test_data/validation/stratum/gbt_with_transactions.json"
        );

        // Parse the JSON into BlockTemplate
        let block_template: BlockTemplate =
            serde_json::from_str(json_content).expect("Failed to parse JSON into BlockTemplate");

        // Verify we have transactions
        assert!(!block_template.transactions.is_empty());

        // Take the first transaction for detailed testing
        let first_tx = &block_template.transactions[0];

        // Convert to Bitcoin Transaction
        let btc_tx = Transaction::try_from(first_tx).unwrap();

        // Verify transaction properties
        assert_eq!(btc_tx.compute_txid().to_string(), first_tx.txid);

        assert_eq!(btc_tx.input.len(), 1);
        assert_eq!(btc_tx.output.len(), 2);
        assert_eq!(btc_tx.input[0].previous_output.vout, 0);
        assert_eq!(
            btc_tx.input[0].previous_output.txid.to_string(),
            "75ee8b3dc65457c130a6ffa301b37140b7c7dd87c8e0a59963d5072c003bc8d6"
        );
        assert_eq!(
            btc_tx.output[0].value,
            bitcoin::Amount::from_btc(49.98985900).unwrap()
        );
    }

    #[test]
    fn test_check_required_rules_accepts_signet_template() {
        // Fixture rules: csv, !segwit, !signet, taproot
        let template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        assert!(template.check_required_rules().is_ok());
    }

    #[test]
    fn test_check_required_rules_accepts_required_consensuscleanup() {
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        template.rules = vec![
            "csv".to_string(),
            "!segwit".to_string(),
            "taproot".to_string(),
            "!consensuscleanup".to_string(),
        ];
        assert!(template.check_required_rules().is_ok());
    }

    #[test]
    fn test_check_required_rules_ignores_unknown_optional_rule() {
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        template.rules = vec!["!segwit".to_string(), "someoptionalrule".to_string()];
        assert!(template.check_required_rules().is_ok());
    }

    #[test]
    fn test_check_required_rules_rejects_unknown_required_rule() {
        let mut template: BlockTemplate = serde_json::from_str(include_str!(
            "../../../../p2poolv2_tests/test_data/gbt/signet/gbt-no-transactions.json"
        ))
        .unwrap();
        template.rules = vec![
            "!segwit".to_string(),
            "!consensuscleanup".to_string(),
            "!futurerule".to_string(),
        ];
        let error = template.check_required_rules().unwrap_err();
        assert_eq!(
            error.message,
            "Block template requires unsupported rules: futurerule"
        );
    }
}
