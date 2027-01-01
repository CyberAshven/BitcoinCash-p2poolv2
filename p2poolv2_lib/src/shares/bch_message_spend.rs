// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Share transactions a wallet signs as a line of text.
//!
//! A share belongs to a key of the miner's own Bitcoin Cash wallet. No wallet
//! signs a share transaction, but many wallets sign a line of text, in
//! Bitcoin's signed-message format. So beside the signatures [`bch_script`]
//! checks, a share may carry a transaction whose owner signed one line that
//! says in plain words what it does:
//!
//! ```text
//! P2Pool BCH mainnet (e51d6c0a): give 3 of my shares to p2pool:q..., fee 0 of 300000000 share units, height 4100, 4250, 4175, digest <64 hex>
//! ```
//!
//! Every node writes the line itself, from the transaction and from what it
//! has stored of the shares it spends, and looks which key signed it. A page
//! that shows a wallet another line than the true one gets a signature that
//! is worth nothing.
//!
//! The first input carries the signature, every other one an empty script:
//!
//! | Action | Every output spent | First unlocking script | Every output made |
//! |---|---|---|---|
//! | give | the signer's P2PKH | `<signature>` | one P2PKH share address |
//! | lock | the signer's P2PKH | `<signature> <contract>` | the contract's P2SH32 |
//! | claim | the contract's P2SH32 | `<signature> <secret> OP_1 <contract>` | the claim key's P2PKH |
//! | take back | the contract's P2SH32 | `<signature> OP_0 <contract>` | the refund key's P2PKH |
//!
//! [`bch_script`] accepts none of these scripts, so none can be read two ways,
//! and a transaction in any other form is checked there as before.
//!
//! A payout right moves from input `i` to output `i`, whatever units the two
//! hold, so a line that named only units could hide where a payout goes. So
//! there are as many outputs as inputs, all to one address, and shares move
//! one by one: output `i` keeps the root height of input `i`, by which it
//! expires, and holds at most its units. The line names every share by that
//! height, in the order of the inputs, because shares are worth more or less
//! by their age. Only the digest stands behind this list, which a page can
//! make as long as it likes: in a wallet that shows the start of a line, more
//! shares push nothing else out of sight.
//!
//! What the words leave out is fixed (version, lock time and
//! sequences) or in the digest, which commits to the share chain, to every
//! output made and to the id of every output spent.
//!
//! The words say neither how much work stands behind a share nor whether it
//! still carries its payout right: see `docs/sharechain/signed-lines.md`.

use crate::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use crate::config::BitcoinCashNetwork;
use crate::node::behaviour::request_response::genesis_tag;
use crate::out_of_band::voucher::key_hash_of;
use crate::shares::bch_htlc::{
    HtlcContract, OP_0, OP_1, SECRET_LENGTH, minimal_pushes, push_data, secret_hash,
};
use crate::shares::bch_script::{self, BchScriptError, dust_threshold, p2pkh_hash};
use crate::shares::bch_sighash::FORK_ID;
use crate::shares::bch_trade::{Coin, TradeError, check_dust, unsigned_input};
use bitcoin::absolute::LockTime;
use bitcoin::consensus::Encodable;
use bitcoin::hashes::{Hash, HashEngine, sha256d};
use bitcoin::hex::DisplayHex;
use bitcoin::sign_message::MessageSignature;
use bitcoin::transaction::Version;
use bitcoin::{Amount, BlockHash, OutPoint, PubkeyHash, ScriptBuf, Sequence, Transaction, TxOut};
use p2poolv2_wallet::bch_share::BchShareAddress;
use std::collections::HashSet;
use std::ops::RangeInclusive;

/// Names this rule in the share-chain rule tag of the protocol string.
pub const BCH_SIGNED_LINES_RULE_TAG: &str = "signed-lines";

/// Bytes of a wallet's signature: one that says how to recover the key, then
/// R and S.
const SIGNATURE_LENGTH: usize = 65;
/// First bytes of a signature by a key in its short form, one for each of the
/// four ways to recover it.
const SHORT_KEY_FIRST_BYTES: RangeInclusive<u8> = 31..=34;
/// Bytes of the longest unlocking script, a claim: the signature, the secret,
/// `OP_1` and a contract of 97 bytes, with their push opcodes.
const MAX_UNLOCKING_LENGTH: usize = 199;

/// The share chain a line is for: its network and its genesis share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineChain {
    pub network: BitcoinCashNetwork,
    pub genesis: BlockHash,
}

/// What a node writes the line of a transaction from, beside the transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineSource {
    pub chain: LineChain,
    /// The root height of the output each input spends, in order: the height
    /// of the share whose coinbase its units came from.
    pub heights: Vec<u32>,
}

impl LineSource {
    /// The line of `transaction` on `chain`, whose spent outputs have the root
    /// heights that `height_of` finds.
    pub fn read<E>(
        chain: LineChain,
        transaction: &Transaction,
        height_of: impl Fn(&OutPoint) -> Result<u32, E>,
    ) -> Result<Self, E> {
        let heights = transaction
            .input
            .iter()
            .map(|input| height_of(&input.previous_output))
            .collect::<Result<_, _>>()?;
        Ok(Self { chain, heights })
    }
}

/// A coin on the share chain with the root height by which a line names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareCoin {
    pub coin: Coin,
    pub height: u32,
}

/// What a line says is done with shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageAction {
    /// The owner gives them to the share address of this key hash.
    Give { to: [u8; 20] },
    /// The owner locks them in the trade contract.
    Lock(HtlcContract),
    /// The claim key takes them out of the contract with the secret.
    Claim {
        contract: HtlcContract,
        secret: [u8; SECRET_LENGTH],
    },
    /// The refund key takes them back after the refund height.
    TakeBack(HtlcContract),
}

impl MessageAction {
    /// The locking script of every output made.
    fn destination(&self) -> ScriptBuf {
        match self {
            Self::Give { to } => p2pkh_script(to),
            Self::Lock(contract) => contract.locking_script(),
            Self::Claim { contract, .. } => p2pkh_script(&contract.claim_pubkey_hash),
            Self::TakeBack(contract) => p2pkh_script(&contract.refund_pubkey_hash),
        }
    }

    /// The lock time, and the sequence of every input.
    fn timing(&self) -> (LockTime, Sequence) {
        match self {
            Self::TakeBack(contract) => (
                LockTime::from_consensus(contract.refund_height),
                Sequence::ENABLE_LOCKTIME_NO_RBF,
            ),
            Self::Give { .. } | Self::Lock(_) | Self::Claim { .. } => {
                (LockTime::ZERO, Sequence::MAX)
            }
        }
    }

    /// The first input's unlocking script with the wallet's `signature`.
    fn unlocking_script(&self, signature: &[u8; SIGNATURE_LENGTH]) -> ScriptBuf {
        let mut script = Vec::with_capacity(MAX_UNLOCKING_LENGTH);
        push_data(&mut script, signature);
        match self {
            Self::Give { .. } => {}
            Self::Lock(contract) => push_data(&mut script, &contract.redeem_script()),
            Self::Claim { contract, secret } => {
                push_data(&mut script, secret);
                script.push(OP_1);
                push_data(&mut script, &contract.redeem_script());
            }
            Self::TakeBack(contract) => {
                script.push(OP_0);
                push_data(&mut script, &contract.redeem_script());
            }
        }
        ScriptBuf::from_bytes(script)
    }

    /// What the line says happens to this many `shares`.
    fn words(&self, network: BitcoinCashNetwork, shares: usize) -> String {
        let address =
            |hash: &[u8; 20]| BchShareAddress::new(network.share_network(), *hash).encode();
        match self {
            Self::Give { to } => format!("give {shares} of my shares to {}", address(to)),
            Self::Lock(contract) => format!(
                "lock {shares} of my shares for {} to claim with the secret whose SHA256 is {}, \
                 or for me to take back above share height {}",
                address(&contract.claim_pubkey_hash),
                contract.secret_hash.to_lower_hex_string(),
                contract.refund_height
            ),
            Self::Claim { .. } => format!("claim {shares} of the shares locked for me"),
            Self::TakeBack(_) => format!("take back {shares} of the shares I locked"),
        }
    }
}

/// Why a transaction signed as a line is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MessageSpendError {
    #[error("a transaction signed as a line has version 2, not {0}")]
    Version(i32),
    #[error("the lock time is {lock_time}, not {expected}")]
    LockTime { lock_time: u32, expected: u32 },
    #[error("input {input_index} has sequence {sequence:#010x}, not {expected:#010x}")]
    Sequence {
        input_index: usize,
        sequence: u32,
        expected: u32,
    },
    #[error("input {input_index} has an unlocking script, which only the first input may")]
    LaterInputUnlocked { input_index: usize },
    #[error("{inputs} inputs need as many outputs, not {outputs}")]
    OutputCount { inputs: usize, outputs: usize },
    #[error("output {output_index} does not pay where the line says")]
    Destination { output_index: usize },
    #[error("input {input_index} does not spend a share the line is about")]
    SpentScript { input_index: usize },
    #[error("the contract gives the shares back to another key than their owner's")]
    WayBackToAnother,
    #[error("the secret does not match the contract's secret hash")]
    WrongSecret,
    #[error("the inputs hold more share units than an amount can")]
    UnitsOverflow,
    #[error("output {output_index} holds more share units than the input of its place")]
    MoreThanItsInput { output_index: usize },
    #[error("the signature begins with {0}, not with 31 to 34 as one by a key in short form")]
    FirstByte(u8),
    #[error("the signature's R or S is not below the order of the curve")]
    OutOfRange,
    #[error("the signature has a high S value")]
    HighS,
    #[error("the owner of the shares did not sign this line: {line}")]
    NotSignedByOwner { line: String },
}

/// Check every input of a non-coinbase share transaction, as
/// [`bch_script::verify_transaction`] does, for a share whose version may
/// carry signed lines, written from `source`.
///
/// `None` is a version without them: such a transaction is then as invalid as
/// it always was.
pub fn verify_transaction(
    transaction: &Transaction,
    spent_outputs: &[(usize, TxOut)],
    source: Option<&LineSource>,
) -> Result<(), BchScriptError> {
    let Some((source, spend)) = source.zip(MessageSpend::read(transaction)) else {
        return bch_script::verify_transaction(transaction, spent_outputs);
    };
    let one_for_each_input = source.heights.len() == transaction.input.len()
        && spent_outputs.len() == transaction.input.len()
        && spent_outputs
            .iter()
            .enumerate()
            .all(|(position, (input_index, _))| *input_index == position);
    if !one_for_each_input {
        return Err(BchScriptError::SpentOutputsMismatch);
    }
    if let Some(input_index) = transaction
        .input
        .iter()
        .position(|input| !input.witness.is_empty())
    {
        return Err(BchScriptError::WitnessPresent { input_index });
    }
    spend
        .verify(source, transaction, spent_outputs)
        .map_err(BchScriptError::Message)
}

/// Whether `transaction` has one of the four forms: their first unlocking
/// script and, in a gift, a first output to a share address. Only a share whose
/// version carries them may hold it.
pub fn is_signed_as_a_line(transaction: &Transaction) -> bool {
    MessageSpend::read(transaction).is_some()
}

/// What the first input of a transaction signed as a line says.
struct MessageSpend {
    action: MessageAction,
    signature: [u8; SIGNATURE_LENGTH],
}

impl MessageSpend {
    /// The action and its signature, or `None` when the first unlocking script
    /// is none of the four, or the one of a gift whose first output is no share
    /// address.
    fn read(transaction: &Transaction) -> Option<Self> {
        let pushes = minimal_pushes(transaction.input.first()?.script_sig.as_bytes())?;
        let (signature, arguments) = pushes.split_first()?;
        let signature = <[u8; SIGNATURE_LENGTH]>::try_from(*signature).ok()?;
        let action = match arguments {
            [] => {
                let first_output = transaction.output.first()?;
                MessageAction::Give {
                    to: *p2pkh_hash(first_output.script_pubkey.as_bytes())?,
                }
            }
            [script] => MessageAction::Lock(HtlcContract::from_redeem_script(script)?),
            [secret, [1], script] => MessageAction::Claim {
                contract: HtlcContract::from_redeem_script(script)?,
                secret: <[u8; SECRET_LENGTH]>::try_from(*secret).ok()?,
            },
            [[], script] => MessageAction::TakeBack(HtlcContract::from_redeem_script(script)?),
            _ => return None,
        };
        Some(Self { action, signature })
    }

    /// Check a transaction with one spent output and one height for each
    /// input. The signature comes last, the only check that costs more than a
    /// look.
    fn verify(
        &self,
        source: &LineSource,
        transaction: &Transaction,
        spent_outputs: &[(usize, TxOut)],
    ) -> Result<(), MessageSpendError> {
        self.check_form(transaction)?;
        let owner = self.owner(spent_outputs)?;
        let units = Units::of(transaction, spent_outputs)?;
        self.check_signature(&owner, line(source, &self.action, transaction, &units))
    }

    /// Check everything the action fixes in the transaction itself.
    fn check_form(&self, transaction: &Transaction) -> Result<(), MessageSpendError> {
        if transaction.version != Version::TWO {
            return Err(MessageSpendError::Version(transaction.version.0));
        }
        let (lock_time, sequence) = self.action.timing();
        if transaction.lock_time != lock_time {
            return Err(MessageSpendError::LockTime {
                lock_time: transaction.lock_time.to_consensus_u32(),
                expected: lock_time.to_consensus_u32(),
            });
        }
        let mut inputs = transaction.input.iter();
        if let Some(input_index) = inputs.position(|input| input.sequence != sequence) {
            return Err(MessageSpendError::Sequence {
                input_index,
                sequence: transaction.input[input_index].sequence.to_consensus_u32(),
                expected: sequence.to_consensus_u32(),
            });
        }
        let mut later_inputs = transaction.input.iter().skip(1);
        if let Some(position) = later_inputs.position(|input| !input.script_sig.is_empty()) {
            return Err(MessageSpendError::LaterInputUnlocked {
                input_index: position + 1,
            });
        }
        if transaction.output.len() != transaction.input.len() {
            return Err(MessageSpendError::OutputCount {
                inputs: transaction.input.len(),
                outputs: transaction.output.len(),
            });
        }
        let destination = self.action.destination();
        match transaction
            .output
            .iter()
            .position(|output| output.script_pubkey != destination)
        {
            Some(output_index) => Err(MessageSpendError::Destination { output_index }),
            None => Ok(()),
        }
    }

    /// The hash of the key that has to sign, which owns every share spent.
    fn owner(&self, spent_outputs: &[(usize, TxOut)]) -> Result<[u8; 20], MessageSpendError> {
        let (owner, spent_script) = match &self.action {
            MessageAction::Give { .. } | MessageAction::Lock(_) => {
                let owner = spent_outputs
                    .first()
                    .and_then(|(_, output)| p2pkh_hash(output.script_pubkey.as_bytes()))
                    .ok_or(MessageSpendError::SpentScript { input_index: 0 })?;
                (*owner, p2pkh_script(owner))
            }
            MessageAction::Claim { contract, .. } => {
                (contract.claim_pubkey_hash, contract.locking_script())
            }
            MessageAction::TakeBack(contract) => {
                (contract.refund_pubkey_hash, contract.locking_script())
            }
        };
        if let Some(input_index) = spent_outputs
            .iter()
            .position(|(_, output)| output.script_pubkey != spent_script)
        {
            return Err(MessageSpendError::SpentScript { input_index });
        }
        match &self.action {
            MessageAction::Lock(contract) if contract.refund_pubkey_hash != owner => {
                Err(MessageSpendError::WayBackToAnother)
            }
            MessageAction::Claim { contract, secret }
                if secret_hash(secret) != contract.secret_hash =>
            {
                Err(MessageSpendError::WrongSecret)
            }
            _ => Ok(owner),
        }
    }

    /// Check that the key with the hash `owner` signed `line`, in the one form
    /// that nobody else can turn into another.
    fn check_signature(&self, owner: &[u8; 20], line: String) -> Result<(), MessageSpendError> {
        let first_byte = self.signature[0];
        if !SHORT_KEY_FIRST_BYTES.contains(&first_byte) {
            return Err(MessageSpendError::FirstByte(first_byte));
        }
        let signature = MessageSignature::from_slice(&self.signature)
            .map_err(|_| MessageSpendError::OutOfRange)?;
        if signature_bytes(&signature) != self.signature {
            return Err(MessageSpendError::HighS);
        }
        if key_hash_of(&signature, &line) != Some(*owner) {
            return Err(MessageSpendError::NotSignedByOwner { line });
        }
        Ok(())
    }
}

/// A share transaction for a wallet to sign as a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsignedMessageSpend {
    action: MessageAction,
    transaction: Transaction,
    heights: Vec<u32>,
    units: Units,
}

impl UnsignedMessageSpend {
    /// Do `action` with `shares`, one output for each, and burn `fee` share
    /// units.
    ///
    /// The fee comes out of the first share that keeps its dust threshold. A
    /// lock has to open its way back while all the shares can be spent, which
    /// the share chain does not ask. Whether the shares belong to the one who
    /// signs, and have the heights they are named by, shows when the share
    /// chain checks the transaction.
    pub fn new(
        action: MessageAction,
        shares: &[ShareCoin],
        fee: Amount,
    ) -> Result<Self, TradeError> {
        if shares.is_empty() {
            return Err(TradeError::NoCoins);
        }
        if let Some(outpoint) = named_twice(shares) {
            return Err(TradeError::SameCoinTwice(outpoint));
        }
        if let MessageAction::Claim { contract, secret } = &action
            && secret_hash(secret) != contract.secret_hash
        {
            return Err(TradeError::WrongSecret);
        }
        if let MessageAction::Lock(contract) = &action {
            check_way_back(contract, shares)?;
        }
        let spent = shares
            .iter()
            .try_fold(Amount::ZERO, |total, share| {
                total.checked_add(share.coin.value)
            })
            .ok_or(TradeError::Overflow)?;
        let destination = action.destination();
        let mut outputs: Vec<TxOut> = shares
            .iter()
            .map(|share| TxOut {
                value: share.coin.value,
                script_pubkey: destination.clone(),
            })
            .collect();
        outputs.iter().try_for_each(check_dust)?;
        burn(&mut outputs, fee)?;
        let (lock_time, sequence) = action.timing();
        Ok(Self {
            action,
            transaction: Transaction {
                version: Version::TWO,
                lock_time,
                input: shares
                    .iter()
                    .map(|share| unsigned_input(share.coin.outpoint, sequence))
                    .collect(),
                output: outputs,
            },
            heights: shares.iter().map(|share| share.height).collect(),
            units: Units { spent, fee },
        })
    }

    /// The transaction without its signature.
    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }

    /// The line the owner signs for the share chain `chain`.
    pub fn line(&self, chain: &LineChain) -> String {
        let source = LineSource {
            chain: *chain,
            heights: self.heights.clone(),
        };
        line(&source, &self.action, &self.transaction, &self.units)
    }

    /// The transaction with the wallet's `signature` of the line, whichever
    /// first byte and half of S the wallet chose.
    pub fn signed(&self, signature: &MessageSignature) -> Transaction {
        let mut transaction = self.transaction.clone();
        transaction.input[0].script_sig = self.action.unlocking_script(&signature_bytes(signature));
        transaction
    }
}

/// The first coin that is in `shares` a second time.
fn named_twice(shares: &[ShareCoin]) -> Option<OutPoint> {
    let mut named = HashSet::with_capacity(shares.len());
    shares
        .iter()
        .map(|share| share.coin.outpoint)
        .find(|outpoint| !named.insert(*outpoint))
}

/// Refuse a lock whose way back opens when the oldest of `shares` has expired:
/// nobody could take that one home.
fn check_way_back(contract: &HtlcContract, shares: &[ShareCoin]) -> Result<(), TradeError> {
    let opens = contract.refund_height + 1;
    let too_late = shares
        .iter()
        .map(|share| share.height)
        .min()
        .map(|height| {
            (
                height,
                ChainDepths::BITCOIN_CASH.last_spendable_height(height),
            )
        })
        .filter(|(_, last)| opens > *last);
    match too_late {
        Some((height, last)) => Err(TradeError::WayBackTooLate {
            opens,
            height,
            last,
        }),
        None => Ok(()),
    }
}

/// Take `fee` units out of the first of `outputs`, which all have the same
/// locking script, that is no dust afterwards.
fn burn(outputs: &mut [TxOut], fee: Amount) -> Result<(), TradeError> {
    let threshold = outputs.first().map_or(0, dust_threshold);
    let required = threshold
        .checked_add(fee.to_sat())
        .ok_or(TradeError::Overflow)?;
    let available = outputs
        .iter()
        .map(|output| output.value.to_sat())
        .max()
        .unwrap_or(0);
    let payer = outputs
        .iter_mut()
        .find(|output| output.value.to_sat() >= required)
        .ok_or(TradeError::InsufficientFunds {
            available,
            required,
        })?;
    payer.value -= fee;
    Ok(())
}

/// The share units a transaction spends and those it burns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Units {
    spent: Amount,
    fee: Amount,
}

impl Units {
    /// The units of `transaction`, which has one output for each input and
    /// puts no unit of one share into the output of another.
    fn of(
        transaction: &Transaction,
        spent_outputs: &[(usize, TxOut)],
    ) -> Result<Self, MessageSpendError> {
        let add = |total: Amount, units| {
            total
                .checked_add(units)
                .ok_or(MessageSpendError::UnitsOverflow)
        };
        let spent = spent_outputs
            .iter()
            .try_fold(Amount::ZERO, |total, (_, output)| add(total, output.value))?;
        let fee = spent_outputs.iter().zip(&transaction.output).try_fold(
            Amount::ZERO,
            |total, ((output_index, spent), made)| {
                let output_index = *output_index;
                let burned = spent
                    .value
                    .checked_sub(made.value)
                    .ok_or(MessageSpendError::MoreThanItsInput { output_index })?;
                add(total, burned)
            },
        )?;
        Ok(Self { spent, fee })
    }
}

/// The line for a `transaction` that does `action`, written from `source`: the
/// one text whose signature moves the shares.
///
/// The list of heights is the one part whose length is not bounded, so nothing
/// that a person has to read stands behind it.
fn line(
    source: &LineSource,
    action: &MessageAction,
    transaction: &Transaction,
    units: &Units,
) -> String {
    let LineSource { chain, heights } = source;
    let named = heights
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "P2Pool BCH {} ({}): {}, fee {} of {} share units, height {named}, digest {}",
        chain.network.name(),
        genesis_tag(chain.genesis),
        action.words(chain.network, heights.len()),
        units.fee.to_sat(),
        units.spent.to_sat(),
        digest(chain.genesis, transaction)
    )
}

/// SHA256d of the whole genesis share hash, the fork id transaction signatures
/// use and the transaction with empty unlocking scripts, as the hash has it.
///
/// The words name the share chain by eight digits and the shares by their
/// height, which several can have. This names them exactly.
fn digest(genesis: BlockHash, transaction: &Transaction) -> String {
    let mut unsigned = transaction.clone();
    unsigned
        .input
        .iter_mut()
        .for_each(|input| input.script_sig = ScriptBuf::new());
    let mut engine = sha256d::Hash::engine();
    engine.input(genesis.as_byte_array());
    engine.input(&FORK_ID.to_le_bytes());
    unsigned
        .consensus_encode(&mut engine)
        .expect("a hash takes every byte");
    sha256d::Hash::from_engine(engine)
        .as_byte_array()
        .to_lower_hex_string()
}

/// The one way a share transaction writes `signature`: the first byte of a key
/// in short form, and S in its lower half. A negated S belongs to the negated
/// nonce point, whose Y is odd when the other's is even.
fn signature_bytes(signature: &MessageSignature) -> [u8; SIGNATURE_LENGTH] {
    let (recovery_id, compact) = signature.signature.serialize_compact();
    let mut low = signature.signature.to_standard();
    low.normalize_s();
    let low = low.serialize_compact();
    let odd_flips = u8::from(low != compact);
    let mut bytes = [0; SIGNATURE_LENGTH];
    bytes[0] = SHORT_KEY_FIRST_BYTES.start() + (recovery_id.to_i32() as u8 ^ odd_flips);
    bytes[1..].copy_from_slice(&low);
    bytes
}

fn p2pkh_script(pubkey_hash: &[u8; 20]) -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(*pubkey_hash))
}

#[cfg(test)]
mod tests;
