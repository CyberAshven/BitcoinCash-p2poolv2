// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

use super::*;
use crate::accounting::payout::sharechain_pplns::pplns_window::ChainDepths;
use crate::out_of_band::note::{Claim, Purpose};
use crate::out_of_band::voucher::{signature_from_base64, ticket_text};
use crate::shares::bch_script::{sig_checks, verify_outputs};
use crate::shares::bch_trade::{TradeKey, build_claim_transaction};
use crate::test_utils::{
    BCH_TRANSFER_SCHNORR_ALL, BCH_TRANSFER_SCRIPT_PUBKEY, TRADE_BUYER_SECRET_KEY, TRADE_SECRET,
    TRADE_SELLER_SECRET_KEY,
};
use bitcoin::consensus::encode::deserialize_hex;
use bitcoin::hex::FromHex;
use bitcoin::{NetworkKind, PrivateKey, Txid};
use serde_json::Value;

/// The share transactions published for porters, described in
/// `docs/porting/spec/05-validation.md`. A program apart from this code wrote
/// them and their lines, and Electron Cash's own code signed the lines. Each
/// refused one has a right signature of its own line, so that only the rule
/// its test names refuses it. The tests of the store look at the heights that
/// the outputs get.
const VECTORS: &str = include_str!("../../../../docs/porting/vectors/message_spends.json");
const GENESIS_VECTORS: &str = include_str!("../../../../docs/porting/vectors/genesis.json");

/// One published share transaction: the outputs it spends, their heights and
/// the share chain it is for.
struct Vector {
    fields: Value,
    source: LineSource,
    transaction: Transaction,
    spent: Vec<(usize, TxOut)>,
}

impl Vector {
    fn accepted(name: &str) -> Self {
        Self::read("accepted", name)
    }

    fn refused(name: &str) -> Self {
        Self::read("refused", name)
    }

    fn read(group: &str, name: &str) -> Self {
        let vectors: Value = serde_json::from_str(VECTORS).unwrap();
        let genesis: Value = serde_json::from_str(GENESIS_VECTORS).unwrap();
        let fields = vectors[group][name].clone();
        let network = fields["network"].as_str().unwrap();
        let share_hash = genesis["networks"][network]["share_hash"].as_str().unwrap();
        let chain = LineChain {
            network: serde_json::from_value(fields["network"].clone()).unwrap(),
            genesis: share_hash.parse().unwrap(),
        };
        let published = fields["spent"].as_array().unwrap();
        let heights = published
            .iter()
            .map(|output| output["height"].as_u64().unwrap() as u32)
            .collect();
        let spent = published
            .iter()
            .map(|output| TxOut {
                value: Amount::from_sat(output["value"].as_u64().unwrap()),
                script_pubkey: ScriptBuf::from_hex(output["script"].as_str().unwrap()).unwrap(),
            })
            .enumerate()
            .collect();
        Self {
            transaction: deserialize_hex(fields["transaction"].as_str().unwrap()).unwrap(),
            source: LineSource { chain, heights },
            spent,
            fields,
        }
    }

    /// What a share of a version with signed lines says to the transaction.
    fn verdict(&self) -> Result<(), BchScriptError> {
        verify_transaction(&self.transaction, &self.spent, Some(&self.source))
    }

    /// The rule of signed lines that refuses the transaction.
    fn refusal(&self) -> MessageSpendError {
        match self.verdict() {
            Err(BchScriptError::Message(error)) => error,
            other => panic!("not refused by a rule of signed lines: {other:?}"),
        }
    }

    fn text(&self, field: &str) -> &str {
        self.fields[field].as_str().unwrap()
    }

    fn signature(&self) -> MessageSignature {
        signature_from_base64(self.text("signature_base64")).unwrap()
    }

    /// What a page needs to know to build the same transaction itself.
    fn unsigned(&self) -> UnsignedMessageSpend {
        let contract = || {
            let script = Vec::<u8>::from_hex(self.text("redeem_script")).unwrap();
            HtlcContract::from_redeem_script(&script).unwrap()
        };
        let action = match self.text("action") {
            "give" => MessageAction::Give {
                to: <[u8; 20]>::from_hex(self.text("to")).unwrap(),
            },
            "lock" => MessageAction::Lock(contract()),
            "claim" => MessageAction::Claim {
                contract: contract(),
                secret: <[u8; 32]>::from_hex(self.text("secret")).unwrap(),
            },
            "take back" => MessageAction::TakeBack(contract()),
            other => panic!("action {other}"),
        };
        let shares: Vec<ShareCoin> = self
            .transaction
            .input
            .iter()
            .zip(&self.spent)
            .zip(&self.source.heights)
            .map(|((input, (_, output)), height)| ShareCoin {
                coin: Coin {
                    outpoint: input.previous_output,
                    value: output.value,
                },
                height: *height,
            })
            .collect();
        let fee = Amount::from_sat(self.fields["fee"].as_u64().unwrap());
        UnsignedMessageSpend::new(action, &shares, fee).unwrap()
    }

    /// The line a page shows for it.
    fn line(&self) -> String {
        self.unsigned().line(&self.source.chain)
    }
}

/// A share of `units` with an id of `byte`s, mined at height 1.
fn share(byte: u8, units: u64) -> ShareCoin {
    ShareCoin {
        coin: Coin {
            outpoint: OutPoint::new(Txid::from_byte_array([byte; 32]), 0),
            value: Amount::from_sat(units),
        },
        height: 1,
    }
}

#[test]
fn a_wallet_gives_shares_by_signing_a_line() {
    let vector = Vector::accepted("give");
    assert_eq!(vector.verdict(), Ok(()));
    assert_eq!(verify_outputs(&vector.transaction), Ok(()));
    assert_eq!(
        vector.line(),
        "P2Pool BCH chipnet (ebfe6801): give 3 of my shares to \
         tp2pool:qquqp9k6nptmmjvqt4qquxmr9lumwjlcgve0dl0nr9, fee 0 of 300000000 share units, \
         height 4100, 4250, 4175, \
         digest 6dde5ffef014dd1317909792282580cb6f33e1a2d5f1a715502bfcf49a0391fe"
    );
    assert_eq!(
        vector.unsigned().signed(&vector.signature()),
        vector.transaction
    );
}

#[test]
fn a_wallet_gives_one_share_on_mainnet_and_burns_a_fee() {
    let vector = Vector::accepted("give_one_on_mainnet");
    assert_eq!(vector.verdict(), Ok(()));
    assert_eq!(verify_outputs(&vector.transaction), Ok(()));
    assert_eq!(
        vector.line(),
        "P2Pool BCH mainnet (e51d6c0a): give 1 of my shares to \
         p2pool:qquqp9k6nptmmjvqt4qquxmr9lumwjlcgv35yhuyvh, fee 546 of 100000000 share units, \
         height 4100, digest 5631a5e9be914db9d09b0ed6286a220ce734ccdb34c75582dd3c498de8ba4dfc"
    );
    assert_eq!(
        vector.unsigned().signed(&vector.signature()),
        vector.transaction
    );
}

#[test]
fn a_wallet_locks_shares_by_signing_a_line() {
    let vector = Vector::accepted("lock");
    assert_eq!(vector.verdict(), Ok(()));
    assert_eq!(verify_outputs(&vector.transaction), Ok(()));
    assert_eq!(
        vector.line(),
        "P2Pool BCH chipnet (ebfe6801): lock 2 of my shares for \
         tp2pool:qquqp9k6nptmmjvqt4qquxmr9lumwjlcgve0dl0nr9 to claim with the secret whose \
         SHA256 is 425ed4e4a36b30ea21b90e21c712c649e8214c29b7eaf68089d1039c6e55384c, or for me \
         to take back above share height 4200, fee 1000 of 170000000 share units, \
         height 4100, 4250, \
         digest 96a4dfc97e3d389a6548e2bc996715c1dbb38557efc732b15ac68c6734792797"
    );
    assert_eq!(
        vector.unsigned().signed(&vector.signature()),
        vector.transaction
    );
}

#[test]
fn a_wallet_claims_shares_by_signing_a_line() {
    let vector = Vector::accepted("claim");
    assert_eq!(vector.verdict(), Ok(()));
    assert_eq!(verify_outputs(&vector.transaction), Ok(()));
    assert_eq!(
        vector.line(),
        "P2Pool BCH chipnet (ebfe6801): claim 2 of the shares locked for me, \
         fee 0 of 169999000 share units, height 4100, 4250, \
         digest 95b25bc66e198fd87f4288bf38b223ba53e21a1a33ce0375fc4ee2139b53963f"
    );
    assert_eq!(
        vector.unsigned().signed(&vector.signature()),
        vector.transaction
    );
}

#[test]
fn a_wallet_takes_shares_back_by_signing_a_line() {
    let vector = Vector::accepted("take_back");
    assert_eq!(vector.verdict(), Ok(()));
    assert_eq!(verify_outputs(&vector.transaction), Ok(()));
    assert_eq!(
        vector.line(),
        "P2Pool BCH chipnet (ebfe6801): take back 2 of the shares I locked, \
         fee 0 of 169999000 share units, height 4100, 4250, \
         digest 08ccbb64ea6b47788fa0d28d79fc81e4913cad6e9ecac821358fdf8308fc8330"
    );
    assert_eq!(
        vector.unsigned().signed(&vector.signature()),
        vector.transaction
    );
}

/// Whoever builds the transaction decides how many shares it names. In a
/// wallet that shows only the start of a line, a long list of heights would
/// push what stands behind it out of sight.
#[test]
fn more_shares_push_nothing_out_of_sight() {
    let chain = Vector::accepted("lock").source.chain;
    let contract = HtlcContract::new([1; 32], [2; 20], [3; 20], 100).unwrap();
    let before_the_heights = |shares: u8| {
        let shares: Vec<ShareCoin> = (0..shares).map(|byte| share(byte, 100_000_000)).collect();
        let lock = MessageAction::Lock(contract);
        let unsigned = UnsignedMessageSpend::new(lock, &shares, Amount::ZERO).unwrap();
        unsigned.line(&chain).find(", height 1, ").unwrap()
    };
    assert_eq!(before_the_heights(200), before_the_heights(100));
}

/// The heights a contract may open the way back at, first and last.
#[test]
fn a_lock_opens_the_way_back_from_height_17_to_499999999() {
    let lowest = Vector::accepted("lock_with_the_lowest_refund_height");
    let highest = Vector::accepted("lock_with_the_highest_refund_height");
    assert_eq!(lowest.verdict(), Ok(()));
    assert_eq!(highest.verdict(), Ok(()));
    let opens_above = |vector: Vector, height: &str| {
        let words = format!("take back above share height {height}, ");
        vector.text("line").contains(&words)
    };
    assert!(opens_above(lowest, "17"));
    assert!(opens_above(highest, "499999999"));
}

#[test]
fn a_lock_that_opens_the_way_back_below_height_17_is_refused() {
    assert_eq!(
        Vector::refused("lock_with_a_refund_height_of_16").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

/// From there on the number would be a time.
#[test]
fn a_lock_that_opens_the_way_back_from_500000000_is_refused() {
    assert_eq!(
        Vector::refused("lock_with_a_refund_height_of_500000000").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

/// A share of a version without signed lines passes no chain, and refuses
/// each of them as it always did.
#[test]
fn a_version_without_signed_lines_refuses_all_four() {
    let unsupported = Err(BchScriptError::UnsupportedScript { input_index: 0 });
    let refused = |name| {
        let vector = Vector::accepted(name);
        verify_transaction(&vector.transaction, &vector.spent, None)
    };
    assert_eq!(refused("give"), unsupported);
    assert_eq!(refused("lock"), unsupported);
    assert_eq!(refused("claim"), unsupported);
    assert_eq!(refused("take_back"), unsupported);
}

#[test]
fn a_transfer_signed_as_today_stays_valid() {
    let script_pubkey = ScriptBuf::from_hex(BCH_TRANSFER_SCRIPT_PUBKEY).unwrap();
    let spent = [
        (
            0,
            TxOut {
                value: Amount::from_sat(50_000),
                script_pubkey: script_pubkey.clone(),
            },
        ),
        (
            1,
            TxOut {
                value: Amount::from_sat(70_000),
                script_pubkey,
            },
        ),
    ];
    let transaction: Transaction = deserialize_hex(BCH_TRANSFER_SCHNORR_ALL).unwrap();
    let source = Vector::accepted("give").source;
    assert_eq!(verify_transaction(&transaction, &spent, None), Ok(()));
    assert_eq!(
        verify_transaction(&transaction, &spent, Some(&source)),
        Ok(())
    );
}

/// Its signatures have 65 bytes with their type, like one of a line, and it
/// has as many outputs as inputs.
#[test]
fn a_transaction_its_key_signs_itself_is_no_line() {
    let transfer = Vector::read("ordinary", "transfer");
    assert!(!is_signed_as_a_line(&transfer.transaction));
    assert_eq!(transfer.verdict(), Ok(()));
    assert_eq!(
        verify_transaction(&transfer.transaction, &transfer.spent, None),
        Ok(())
    );
}

#[test]
fn a_claim_signed_as_today_stays_valid() {
    let key = |secret| TradeKey::new(PrivateKey::from_slice(secret, NetworkKind::Test).unwrap());
    let (seller, buyer) = (key(&TRADE_SELLER_SECRET_KEY), key(&TRADE_BUYER_SECRET_KEY));
    let contract = HtlcContract::new(
        secret_hash(&TRADE_SECRET),
        buyer.pubkey_hash(),
        seller.pubkey_hash(),
        5_000,
    )
    .unwrap();
    let coin = Coin {
        outpoint: OutPoint::new(Txid::from_byte_array([0x11; 32]), 0),
        value: Amount::from_sat(100_000_000),
    };
    let claim = build_claim_transaction(
        &coin,
        &contract,
        &buyer,
        &TRADE_SECRET,
        &buyer.p2pkh_script(),
        0,
    )
    .unwrap();
    let spent = [(
        0,
        TxOut {
            value: coin.value,
            script_pubkey: contract.locking_script(),
        },
    )];
    let source = Vector::accepted("give").source;
    assert_eq!(verify_transaction(&claim, &spent, Some(&source)), Ok(()));
}

/// The line is hashed once, but a share still counts one check for each
/// input, so that a signed line moves no more shares than signatures do.
#[test]
fn a_signed_line_counts_a_sig_check_for_each_input() {
    assert_eq!(sig_checks(&Vector::accepted("give").transaction), 3);
}

#[test]
fn a_key_in_long_form_is_refused() {
    assert_eq!(
        Vector::refused("key_in_long_form").refusal(),
        MessageSpendError::FirstByte(28)
    );
}

#[test]
fn a_first_byte_above_34_is_refused() {
    assert_eq!(
        Vector::refused("first_byte_too_high").refusal(),
        MessageSpendError::FirstByte(35)
    );
}

/// The key is in short form, and only the first byte says otherwise. Both
/// would recover the owner, so anybody could change the transaction's id.
#[test]
fn a_first_byte_below_31_is_refused_for_a_key_in_short_form() {
    assert_eq!(
        Vector::refused("first_byte_too_low").refusal(),
        MessageSpendError::FirstByte(28)
    );
}

/// Anybody could turn S around in a signature they see, and with it the
/// transaction's id.
#[test]
fn a_high_s_is_refused() {
    assert_eq!(
        Vector::refused("high_s").refusal(),
        MessageSpendError::HighS
    );
}

#[test]
fn an_r_past_the_order_of_the_curve_is_refused() {
    let mut vector = Vector::accepted("give");
    let mut unlocking = vector.transaction.input[0].script_sig.to_bytes();
    unlocking[2..34].fill(0xff);
    vector.transaction.input[0].script_sig = ScriptBuf::from_bytes(unlocking);
    assert_eq!(vector.refusal(), MessageSpendError::OutOfRange);
}

#[test]
fn a_line_signed_by_another_key_is_refused_with_the_right_line() {
    let vector = Vector::refused("signed_by_another_key");
    assert_eq!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner {
            line: vector.text("line").to_string()
        }
    );
}

#[test]
fn the_line_of_another_network_is_refused() {
    assert_eq!(
        Vector::refused("line_of_another_network").refusal(),
        MessageSpendError::NotSignedByOwner {
            line: Vector::accepted("give").text("line").to_string()
        }
    );
}

/// The same network, but another share chain on it.
#[test]
fn the_line_of_another_share_chain_is_refused() {
    let mut vector = Vector::accepted("give");
    vector.source.chain.genesis = BlockHash::from_byte_array([0x99; 32]);
    let line = vector.line();
    assert_eq!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner { line }
    );
}

/// A page that says "the old share of height 4251" and moves the one of 4250
/// gets nothing.
#[test]
fn a_line_that_names_another_height_is_refused() {
    assert_eq!(
        Vector::refused("line_with_another_height").refusal(),
        MessageSpendError::NotSignedByOwner {
            line: Vector::accepted("give").text("line").to_string()
        }
    );
}

/// The line has only the sum of what is burned. The digest has it one by one.
#[test]
fn a_fee_taken_from_another_share_is_refused() {
    let mut vector = Vector::accepted("lock");
    vector.transaction.output[0].value += Amount::from_sat(1_000);
    vector.transaction.output[1].value -= Amount::from_sat(1_000);
    assert!(matches!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner { .. }
    ));
}

#[test]
fn another_share_spent_with_the_same_signature_is_refused() {
    let mut vector = Vector::accepted("give");
    vector.transaction.input[2].previous_output.vout += 1;
    assert!(matches!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner { .. }
    ));
}

#[test]
fn another_version_is_refused() {
    assert_eq!(
        Vector::refused("version_1").refusal(),
        MessageSpendError::Version(1)
    );
    assert_eq!(
        Vector::refused("version_3").refusal(),
        MessageSpendError::Version(3)
    );
}

#[test]
fn a_lock_time_on_a_gift_is_refused() {
    assert_eq!(
        Vector::refused("lock_time_set").refusal(),
        MessageSpendError::LockTime {
            lock_time: 100,
            expected: 0
        }
    );
}

#[test]
fn a_sequence_that_is_not_final_is_refused_on_a_gift() {
    assert_eq!(
        Vector::refused("sequence_not_final").refusal(),
        MessageSpendError::Sequence {
            input_index: 1,
            sequence: 0xffff_fffe,
            expected: 0xffff_ffff
        }
    );
}

#[test]
fn an_unlocking_script_on_a_later_input_is_refused() {
    assert_eq!(
        Vector::refused("second_input_unlocked").refusal(),
        MessageSpendError::LaterInputUnlocked { input_index: 1 }
    );
}

#[test]
fn an_output_less_than_inputs_is_refused() {
    assert_eq!(
        Vector::refused("one_output_less").refusal(),
        MessageSpendError::OutputCount {
            inputs: 3,
            outputs: 2
        }
    );
}

#[test]
fn an_output_more_than_inputs_is_refused() {
    assert_eq!(
        Vector::refused("one_output_more").refusal(),
        MessageSpendError::OutputCount {
            inputs: 3,
            outputs: 4
        }
    );
}

#[test]
fn a_second_destination_is_refused() {
    assert_eq!(
        Vector::refused("two_destinations").refusal(),
        MessageSpendError::Destination { output_index: 2 }
    );
}

#[test]
fn a_share_of_another_owner_among_them_is_refused() {
    assert_eq!(
        Vector::refused("shares_of_two_owners").refusal(),
        MessageSpendError::SpentScript { input_index: 1 }
    );
}

#[test]
fn a_gift_of_more_units_than_there_are_is_refused() {
    assert_eq!(
        Vector::refused("pays_more_than_it_spends").refusal(),
        MessageSpendError::MoreThanItsInput { output_index: 0 }
    );
}

/// Each output takes over the height of its own input, so units that changed
/// places would live as long as a younger share.
#[test]
fn units_of_one_share_in_the_output_of_another_are_refused() {
    assert_eq!(
        Vector::refused("an_output_above_its_input").refusal(),
        MessageSpendError::MoreThanItsInput { output_index: 0 }
    );
}

#[test]
fn units_past_what_an_amount_holds_are_refused() {
    let mut vector = Vector::accepted("give");
    vector.spent[0].1.value = Amount::MAX;
    assert_eq!(vector.refusal(), MessageSpendError::UnitsOverflow);
}

#[test]
fn a_gift_to_a_contract_is_refused() {
    assert_eq!(
        Vector::refused("give_to_a_contract").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

#[test]
fn a_gift_out_of_a_contract_is_refused() {
    assert_eq!(
        Vector::refused("give_out_of_a_contract").refusal(),
        MessageSpendError::SpentScript { input_index: 0 }
    );
}

/// The wallet would show the terms of one contract and lock under another.
#[test]
fn a_lock_to_another_contract_than_it_shows_is_refused() {
    assert_eq!(
        Vector::refused("lock_to_another_contract").refusal(),
        MessageSpendError::Destination { output_index: 0 }
    );
}

/// The line says "for me to take back", so nobody else may be named there.
#[test]
fn a_lock_that_another_key_takes_back_is_refused() {
    assert_eq!(
        Vector::refused("lock_with_the_way_back_to_another").refusal(),
        MessageSpendError::WayBackToAnother
    );
}

#[test]
fn a_lock_to_a_script_that_is_no_contract_is_refused() {
    assert_eq!(
        Vector::refused("lock_to_a_script_that_is_no_contract").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

#[test]
fn a_claim_with_another_secret_is_refused() {
    assert_eq!(
        Vector::refused("claim_with_another_secret").refusal(),
        MessageSpendError::WrongSecret
    );
}

/// The contract hashes these 31 bytes, but it asks for 32.
#[test]
fn a_claim_with_a_short_secret_is_refused() {
    assert_eq!(
        Vector::refused("claim_with_a_short_secret").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

/// The number says which way out of the contract is taken. With any other one
/// accepted, anybody could change the transaction's id.
#[test]
fn a_claim_or_take_back_with_another_number_is_refused() {
    let unsupported = Err(BchScriptError::UnsupportedScript { input_index: 0 });
    let claim = Vector::refused("claim_with_another_selector");
    let take_back = Vector::refused("take_back_with_another_selector");
    assert_eq!(claim.verdict(), unsupported);
    assert_eq!(take_back.verdict(), unsupported);
}

/// The line names no address, so the shares can only go to the signer's own.
#[test]
fn a_claim_to_another_address_is_refused() {
    assert_eq!(
        Vector::refused("claim_to_another_address").refusal(),
        MessageSpendError::Destination { output_index: 0 }
    );
}

#[test]
fn a_claim_by_the_seller_is_refused() {
    let vector = Vector::refused("claim_by_the_seller");
    assert_eq!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner {
            line: vector.text("line").to_string()
        }
    );
}

#[test]
fn a_claim_out_of_another_contract_is_refused() {
    assert_eq!(
        Vector::refused("claim_out_of_another_contract").refusal(),
        MessageSpendError::SpentScript { input_index: 0 }
    );
}

#[test]
fn a_lock_time_below_the_refund_height_takes_nothing_back() {
    assert_eq!(
        Vector::refused("take_back_too_early").refusal(),
        MessageSpendError::LockTime {
            lock_time: 4_199,
            expected: 4_200
        }
    );
}

/// One way to write a transaction is enough, and leaves nothing to say about
/// a later height in the line.
#[test]
fn a_lock_time_above_the_refund_height_is_refused() {
    assert_eq!(
        Vector::refused("take_back_later").refusal(),
        MessageSpendError::LockTime {
            lock_time: 4_201,
            expected: 4_200
        }
    );
}

/// A final sequence would switch the lock time off.
#[test]
fn a_final_sequence_takes_nothing_back() {
    assert_eq!(
        Vector::refused("take_back_with_a_final_sequence").refusal(),
        MessageSpendError::Sequence {
            input_index: 1,
            sequence: 0xffff_ffff,
            expected: 0xffff_fffe
        }
    );
}

#[test]
fn a_take_back_to_another_address_is_refused() {
    assert_eq!(
        Vector::refused("take_back_to_another_address").refusal(),
        MessageSpendError::Destination { output_index: 0 }
    );
}

#[test]
fn a_take_back_by_the_buyer_is_refused() {
    let vector = Vector::refused("take_back_by_the_buyer");
    assert_eq!(
        vector.refusal(),
        MessageSpendError::NotSignedByOwner {
            line: vector.text("line").to_string()
        }
    );
}

#[test]
fn a_signature_pushed_the_long_way_is_refused() {
    assert_eq!(
        Vector::refused("signature_pushed_the_long_way").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

#[test]
fn a_push_too_many_is_refused() {
    assert_eq!(
        Vector::refused("one_push_too_many").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

#[test]
fn a_signature_without_its_first_byte_is_refused() {
    assert_eq!(
        Vector::refused("signature_without_its_first_byte").verdict(),
        Err(BchScriptError::UnsupportedScript { input_index: 0 })
    );
}

/// Every published transaction has its test above.
#[test]
fn no_published_transaction_is_left_out() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    assert_eq!(vectors["refused"].as_object().unwrap().len(), 40);
    assert_eq!(vectors["accepted"].as_object().unwrap().len(), 7);
    assert_eq!(vectors["ordinary"].as_object().unwrap().len(), 1);
}

/// A miner signs a ticket for an out-of-band transaction with the same key
/// and in the same format. Only the words keep it from moving shares.
#[test]
fn no_ticket_says_what_a_line_that_moves_shares_says() {
    let gift = Vector::accepted("give");
    let chain = gift.source.chain;
    let claim = Claim {
        id: Txid::from_byte_array([1; 32]),
        fee: 1_000,
        size: 250,
        expiry: 5_000,
    };
    let says_my_shares = |purpose| {
        ticket_text(chain.network, chain.genesis, purpose, &claim)
            .starts_with("P2Pool BCH chipnet (ebfe6801): my shares ")
    };
    assert!(says_my_shares(Purpose::Note));
    assert!(says_my_shares(Purpose::Swap));
    let begins = |vector: Vector, words: &str| {
        let line = vector.line();
        line.strip_prefix("P2Pool BCH chipnet (ebfe6801): ")
            .is_some_and(|says| says.starts_with(words))
    };
    assert!(begins(gift, "give "));
    assert!(begins(Vector::accepted("lock"), "lock "));
    assert!(begins(Vector::accepted("claim"), "claim "));
    assert!(begins(Vector::accepted("take_back"), "take back "));
}

/// Bitcoin Cash has no witness, and an id does not commit to one.
#[test]
fn a_witness_beside_a_signed_line_is_refused() {
    let mut vector = Vector::accepted("give");
    vector.transaction.input[1].witness.push([1]);
    assert_eq!(
        vector.verdict(),
        Err(BchScriptError::WitnessPresent { input_index: 1 })
    );
}

#[test]
fn a_signed_line_needs_every_spent_output() {
    let mut vector = Vector::accepted("give");
    vector.spent.pop();
    assert_eq!(vector.verdict(), Err(BchScriptError::SpentOutputsMismatch));
}

#[test]
fn a_signed_line_needs_the_height_of_every_share() {
    let mut vector = Vector::accepted("give");
    vector.source.heights.pop();
    assert_eq!(vector.verdict(), Err(BchScriptError::SpentOutputsMismatch));
}

/// The other side of a trade reads the secret from the claim.
#[test]
fn a_signed_claim_shows_the_secret() {
    let vector = Vector::accepted("claim");
    let script = Vec::<u8>::from_hex(vector.text("redeem_script")).unwrap();
    let contract = HtlcContract::from_redeem_script(&script).unwrap();
    assert_eq!(
        contract.find_secret(&vector.transaction),
        Some(TRADE_SECRET)
    );
    assert_eq!(
        contract.find_secret(&Vector::accepted("take_back").transaction),
        None
    );
}

/// Some wallets leave S high. The page turns it around, which needs no key.
#[test]
fn a_high_s_from_a_wallet_is_brought_down() {
    let vector = Vector::accepted("give");
    let high = Vector::refused("high_s").signature();
    assert_eq!(vector.unsigned().signed(&high), vector.transaction);
}

#[test]
fn nothing_to_spend_makes_no_transaction() {
    let gift = MessageAction::Give { to: [7; 20] };
    assert_eq!(
        UnsignedMessageSpend::new(gift, &[], Amount::ZERO).err(),
        Some(TradeError::NoCoins)
    );
}

/// The first share holds 1,000 units, which would leave dust, so the second
/// one pays.
#[test]
fn the_fee_comes_out_of_the_first_share_that_can_pay_it() {
    let spend = UnsignedMessageSpend::new(
        MessageAction::Give { to: [7; 20] },
        &[share(1, 1_000), share(2, 1_046), share(3, 100_000_000)],
        Amount::from_sat(500),
    )
    .unwrap();
    let units: Vec<u64> = spend
        .transaction()
        .output
        .iter()
        .map(|output| output.value.to_sat())
        .collect();
    assert_eq!(units, [1_000, 546, 100_000_000]);
}

#[test]
fn a_fee_that_would_leave_dust_is_refused() {
    let gift = MessageAction::Give { to: [7; 20] };
    assert_eq!(
        UnsignedMessageSpend::new(gift, &[share(1, 1_045)], Amount::from_sat(500)).err(),
        Some(TradeError::InsufficientFunds {
            available: 1_045,
            required: 1_046
        })
    );
}

/// The way back is open above its height, so the last one that lets the older
/// share come home is one below that share's last.
#[test]
fn a_lock_that_opens_the_way_back_too_late_is_not_made() {
    let last = ChainDepths::BITCOIN_CASH.last_spendable_height(1);
    let younger = ShareCoin {
        height: 2,
        ..share(2, 100_000_000)
    };
    let locked = |refund_height| {
        let contract = HtlcContract::new([1; 32], [2; 20], [3; 20], refund_height).unwrap();
        let lock = MessageAction::Lock(contract);
        UnsignedMessageSpend::new(lock, &[younger, share(1, 100_000_000)], Amount::ZERO).err()
    };
    assert_eq!(locked(last - 1), None);
    assert_eq!(
        locked(last),
        Some(TradeError::WayBackTooLate {
            opens: last + 1,
            height: 1,
            last
        })
    );
}

/// An output under the contract needs 576 units, 30 more than a key's.
#[test]
fn a_share_with_too_few_units_for_the_contract_is_not_locked() {
    let contract = HtlcContract::new([1; 32], [2; 20], [3; 20], 100).unwrap();
    let locked = |units| {
        let lock = MessageAction::Lock(contract);
        UnsignedMessageSpend::new(lock, &[share(1, units)], Amount::ZERO).err()
    };
    assert_eq!(
        locked(575),
        Some(TradeError::Dust {
            value: 575,
            threshold: 576
        })
    );
    assert_eq!(locked(576), None);
}

#[test]
fn coins_past_what_an_amount_holds_make_no_transaction() {
    let shares = [share(1, u64::MAX), share(2, u64::MAX)];
    let gift = MessageAction::Give { to: [7; 20] };
    assert_eq!(
        UnsignedMessageSpend::new(gift, &shares, Amount::ZERO).err(),
        Some(TradeError::Overflow)
    );
}

/// Every node refuses a transaction that spends an output twice, so the
/// wallet is not asked to sign for one.
#[test]
fn the_same_share_twice_makes_no_transaction() {
    let twice = [share(1, 1_000), share(2, 1_000), share(1, 1_000)];
    let gift = MessageAction::Give { to: [7; 20] };
    assert_eq!(
        UnsignedMessageSpend::new(gift, &twice, Amount::ZERO).err(),
        Some(TradeError::SameCoinTwice(twice[0].coin.outpoint))
    );
}

#[test]
fn a_secret_of_another_contract_makes_no_claim() {
    let contract = HtlcContract::new(secret_hash(&TRADE_SECRET), [2; 20], [3; 20], 5_000).unwrap();
    let claim = MessageAction::Claim {
        contract,
        secret: [0x43; 32],
    };
    assert_eq!(
        UnsignedMessageSpend::new(claim, &[share(1, 100_000_000)], Amount::ZERO).err(),
        Some(TradeError::WrongSecret)
    );
}
