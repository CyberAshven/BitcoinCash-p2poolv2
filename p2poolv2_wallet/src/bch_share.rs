// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bitcoin Cash share-chain address.
//!
//! This is not a payout address and not the Bitcoin taproot share address.
//! Payouts use `bitcoincash`, `bchtest`, and `bchreg`. Bitcoin share ownership
//! uses bech32m with no colon. This form is CashAddr P2PKH, so the script a
//! share coinbase pays is spendable with an ordinary BCH signature, and the
//! prefix plus the CashAddr checksum stop either of the other strings from
//! decoding as this one.
//!
//! The 20-byte hash is what a share header will store. The prefix is not
//! consensus data: the chain already knows its network.
//!
//! The text encoding itself, [`encode_cashaddr`], is shared with payout
//! display: a payout address is the same CashAddr under a payout prefix.

use crate::payout_address::PayoutAddress;
use bitcoin::hashes::Hash;
use bitcoin::{PubkeyHash, ScriptBuf};
use std::ops::Range;

pub(crate) const CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const GENERATOR: [u64; 5] = [
    0x98f2bc8e61,
    0x79b76d99e2,
    0xf33e5fb3c4,
    0xae2eabe2a8,
    0x1e4f43e470,
];
pub(crate) const P2PKH_VERSION: u8 = 0x00;
pub(crate) const P2SH_VERSION: u8 = 0x08;
/// Script hash type with size code 3, a 256-bit hash.
pub(crate) const P2SH32_VERSION: u8 = P2SH_VERSION | 0x03;
/// Type bit that makes types 0 and 1 the token-aware types 2 and 3
/// (CashTokens, "CashAddress Token Support").
pub(crate) const TOKEN_AWARE_TYPE: u8 = 0x10;

/// Script a 20-byte CashAddr payload pays, named by its version byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CashAddrType {
    /// Pay to public key hash, version byte `0x00`.
    PayToPublicKeyHash,
    /// Pay to script hash, version byte `0x08`.
    PayToScriptHash,
}

impl CashAddrType {
    fn version(self) -> u8 {
        match self {
            CashAddrType::PayToPublicKeyHash => P2PKH_VERSION,
            CashAddrType::PayToScriptHash => P2SH_VERSION,
        }
    }
}

/// CashAddr text for a 20-byte hash under `prefix`, including the prefix.
///
/// A share address is this encoding under a share prefix. A payout address
/// is the same encoding under `bitcoincash`, `bchtest` or `bchreg`, which is
/// how the API and CLI spell a Bitcoin Cash payout.
pub fn encode_cashaddr(prefix: &str, address_type: CashAddrType, hash: &[u8; 20]) -> String {
    encode_cashaddr_payload(prefix, address_type.version(), hash)
}

/// Token-aware CashAddr text for a 20-byte hash under `prefix`: type 2 for
/// P2PKH (`z...`) and type 3 for P2SH (`r...`), from CashTokens.
///
/// It names the same locking script as [`encode_cashaddr`] does for the same
/// hash; the type only tells a wallet that the receiver can take tokens.
pub fn encode_token_aware_cashaddr(
    prefix: &str,
    address_type: CashAddrType,
    hash: &[u8; 20],
) -> String {
    encode_cashaddr_payload(prefix, address_type.version() | TOKEN_AWARE_TYPE, hash)
}

/// CashAddr text for a P2SH32 locking script's 32-byte hash under `prefix`.
///
/// Bitcoin Cash wallets pay a P2SH32 output (`OP_HASH256 <hash> OP_EQUAL`,
/// May 2023) to this form: a `p` address with a longer payload than P2SH.
/// The version byte keeps the script hash type and sets the size code for a
/// 256-bit hash.
pub fn encode_p2sh32_cashaddr(prefix: &str, hash: &[u8; 32]) -> String {
    encode_cashaddr_payload(prefix, P2SH32_VERSION, hash)
}

/// CashAddr text for a version byte and hash under `prefix`.
pub fn encode_cashaddr_payload(prefix: &str, version: u8, hash: &[u8]) -> String {
    let mut payload = Vec::with_capacity(1 + hash.len());
    payload.push(version);
    payload.extend_from_slice(hash);
    let payload_five = convert_bits(&payload, 8, 5, true).expect("bytes convert to 5-bit");
    let checksum = create_checksum(prefix, &payload_five);
    let mut characters = String::with_capacity(prefix.len() + 1 + payload_five.len() + 8);
    characters.push_str(prefix);
    characters.push(':');
    for value in payload_five.iter().chain(checksum.iter()) {
        characters.push(CHARSET[*value as usize] as char);
    }
    characters
}

/// The bytes of the public key hash inside a P2PKH script:
/// `OP_DUP OP_HASH160 <20> <hash> OP_EQUALVERIFY OP_CHECKSIG`.
const PUBKEY_HASH_IN_P2PKH: Range<usize> = 3..23;

/// Network a Bitcoin Cash share address names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BchShareNetwork {
    /// CashAddr prefix `p2pool`.
    Mainnet,
    /// CashAddr prefix `tp2pool`. Chipnet, not Bitcoin testnet4.
    Chipnet,
    /// CashAddr prefix `rp2pool`.
    Regtest,
    /// CashAddr prefix `sp2pool`. Bitcoin Cash scalenet. The Bitcoin share
    /// address uses `sp2pool` for signet too, in bech32m (`sp2pool1...`), so
    /// the two never parse as each other.
    Scalenet,
}

impl BchShareNetwork {
    /// CashAddr prefix for this share network.
    pub fn prefix(self) -> &'static str {
        match self {
            BchShareNetwork::Mainnet => "p2pool",
            BchShareNetwork::Chipnet => "tp2pool",
            BchShareNetwork::Regtest => "rp2pool",
            BchShareNetwork::Scalenet => "sp2pool",
        }
    }

    /// CashAddr prefix of this network's payouts: `bitcoincash`, or
    /// `bchtest` for chipnet and scalenet, or `bchreg`.
    pub fn payout_prefix(self) -> &'static str {
        match self {
            BchShareNetwork::Mainnet => "bitcoincash",
            BchShareNetwork::Chipnet | BchShareNetwork::Scalenet => "bchtest",
            BchShareNetwork::Regtest => "bchreg",
        }
    }
}

/// A decoded Bitcoin Cash share address: network plus the 20-byte key hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BchShareAddress {
    /// Network selected by the prefix.
    pub network: BchShareNetwork,
    /// HASH160 of the spend key.
    pub hash: [u8; 20],
}

/// Failure while encoding a Bitcoin Cash payout or decoding a share address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BchShareAddressError {
    message: String,
}

impl std::fmt::Display for BchShareAddressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for BchShareAddressError {}

impl BchShareAddress {
    /// Build an address from a network and a 20-byte key hash.
    pub fn new(network: BchShareNetwork, hash: [u8; 20]) -> Self {
        Self { network, hash }
    }

    /// The share address of the key that `payout` pays on `network`, or
    /// `None` when it pays no single key: only a P2PKH owns shares.
    pub fn of_payout_key(payout: &PayoutAddress, network: BchShareNetwork) -> Option<Self> {
        let script = payout.as_script();
        if !script.is_p2pkh() {
            return None;
        }
        let hash = script.as_bytes()[PUBKEY_HASH_IN_P2PKH].try_into().ok()?;
        Some(Self::new(network, hash))
    }

    /// P2PKH script the share coinbase pays.
    pub fn script_pubkey(self) -> ScriptBuf {
        ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array(self.hash))
    }

    /// CashAddr text form, including the prefix.
    pub fn encode(self) -> String {
        encode_cashaddr(
            self.network.prefix(),
            CashAddrType::PayToPublicKeyHash,
            &self.hash,
        )
    }
}

/// Format a P2PKH, P2SH20 or P2SH32 payout under the chain's CashAddr prefix.
///
/// Errors for any other payout, which has no CashAddr form.
pub fn encode_payout_address(
    address: impl Into<PayoutAddress>,
    network: BchShareNetwork,
) -> Result<String, BchShareAddressError> {
    address
        .into()
        .cashaddr(network)
        .ok_or_else(|| BchShareAddressError {
            message: "payout is not a P2PKH, P2SH20 or P2SH32".to_string(),
        })
}

/// Decode `address` and require `expected`.
pub fn parse(
    address: &str,
    expected: BchShareNetwork,
) -> Result<BchShareAddress, BchShareAddressError> {
    let decoded = decode(address)?;
    if decoded.network != expected {
        return Err(BchShareAddressError {
            message: format!(
                "share address prefix is {:?}, not {expected:?}",
                decoded.network
            ),
        });
    }
    Ok(decoded)
}

/// Decode a CashAddr share address.
pub fn decode(address: &str) -> Result<BchShareAddress, BchShareAddressError> {
    let lowered = if address
        .chars()
        .all(|character| !character.is_ascii_uppercase())
    {
        address.to_string()
    } else if address
        .chars()
        .all(|character| !character.is_ascii_lowercase())
    {
        address.to_ascii_lowercase()
    } else {
        return Err(BchShareAddressError {
            message: "share address mixes uppercase and lowercase".to_string(),
        });
    };
    let Some((prefix, payload)) = lowered.rsplit_once(':') else {
        return Err(BchShareAddressError {
            message: "share address is missing its network prefix".to_string(),
        });
    };
    if prefix.is_empty() || payload.is_empty() {
        return Err(BchShareAddressError {
            message: "share address prefix or payload is empty".to_string(),
        });
    }
    let network = network_for_prefix(prefix)?;
    let data = base32_decode(payload)?;
    let mut expanded = prefix_expand(prefix);
    expanded.extend_from_slice(&data);
    if polymod(&expanded) != 1 {
        return Err(BchShareAddressError {
            message: "share address checksum is invalid".to_string(),
        });
    }
    let payload_bytes =
        convert_bits(&data[..data.len() - 8], 5, 8, false).ok_or_else(|| BchShareAddressError {
            message: "share address payload bits are invalid".to_string(),
        })?;
    decode_payload(&payload_bytes, network)
}

fn network_for_prefix(prefix: &str) -> Result<BchShareNetwork, BchShareAddressError> {
    match prefix {
        "p2pool" => Ok(BchShareNetwork::Mainnet),
        "tp2pool" => Ok(BchShareNetwork::Chipnet),
        "rp2pool" => Ok(BchShareNetwork::Regtest),
        "sp2pool" => Ok(BchShareNetwork::Scalenet),
        "bitcoincash" | "bchtest" | "bchreg" => Err(BchShareAddressError {
            message: "payout CashAddr is not a share address".to_string(),
        }),
        _ => Err(BchShareAddressError {
            message: format!("unknown share address prefix: {prefix}"),
        }),
    }
}

fn decode_payload(
    payload: &[u8],
    network: BchShareNetwork,
) -> Result<BchShareAddress, BchShareAddressError> {
    let Some((version, hash)) = payload.split_first() else {
        return Err(BchShareAddressError {
            message: "share address payload is empty".to_string(),
        });
    };
    if *version != P2PKH_VERSION || hash.len() != 20 {
        return Err(BchShareAddressError {
            message: "share address is not a 20-byte P2PKH".to_string(),
        });
    }
    let mut hash_bytes = [0u8; 20];
    hash_bytes.copy_from_slice(hash);
    Ok(BchShareAddress {
        network,
        hash: hash_bytes,
    })
}

pub(crate) fn prefix_expand(prefix: &str) -> Vec<u8> {
    let mut expanded = Vec::with_capacity(prefix.len() + 1);
    for byte in prefix.bytes() {
        expanded.push(byte & 0x1f);
    }
    expanded.push(0);
    expanded
}

pub(crate) fn polymod(values: &[u8]) -> u64 {
    let mut checksum = 1u64;
    for value in values {
        let top = checksum >> 35;
        checksum = ((checksum & 0x07_ffff_ffff) << 5) ^ u64::from(*value);
        for (index, generator) in GENERATOR.iter().enumerate() {
            if (top >> index) & 1 == 1 {
                checksum ^= generator;
            }
        }
    }
    checksum
}

fn create_checksum(prefix: &str, payload: &[u8]) -> [u8; 8] {
    let mut values = prefix_expand(prefix);
    values.extend_from_slice(payload);
    values.extend_from_slice(&[0u8; 8]);
    let polymod = polymod(&values) ^ 1;
    let mut checksum = [0u8; 8];
    for (index, byte) in checksum.iter_mut().enumerate() {
        *byte = ((polymod >> (5 * (7 - index))) & 0x1f) as u8;
    }
    checksum
}

fn base32_decode(payload: &str) -> Result<Vec<u8>, BchShareAddressError> {
    let mut decoded = Vec::with_capacity(payload.len());
    for character in payload.bytes() {
        let index = CHARSET
            .iter()
            .position(|symbol| *symbol == character)
            .ok_or_else(|| BchShareAddressError {
                message: "share address contains a character outside its alphabet".to_string(),
            })?;
        decoded.push(index as u8);
    }
    Ok(decoded)
}

pub(crate) fn convert_bits(data: &[u8], from: u32, to: u32, pad: bool) -> Option<Vec<u8>> {
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    let maximum = (1u32 << to) - 1;
    let mut converted = Vec::with_capacity(data.len());
    for value in data {
        if u32::from(*value) >> from != 0 {
            return None;
        }
        accumulator = (accumulator << from) | u32::from(*value);
        bits += from;
        while bits >= to {
            bits -= to;
            converted.push(((accumulator >> bits) & maximum) as u8);
        }
    }
    if pad {
        if bits > 0 {
            converted.push(((accumulator << (to - bits)) & maximum) as u8);
        }
    } else if bits >= from || ((accumulator << (to - bits)) & maximum) != 0 {
        return None;
    }
    Some(converted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::Address;

    /// The 32-byte P2SH vector of the CashAddr specification, payload
    /// 3173ef6623c6b48ffd1a3dcc0cc6489b0a07bb47a37f47cfef4fe69de825c060.
    #[test]
    fn p2sh32_matches_the_cashaddr_specification_vector() {
        let hash = [
            0x31, 0x73, 0xef, 0x66, 0x23, 0xc6, 0xb4, 0x8f, 0xfd, 0x1a, 0x3d, 0xcc, 0x0c, 0xc6,
            0x48, 0x9b, 0x0a, 0x07, 0xbb, 0x47, 0xa3, 0x7f, 0x47, 0xcf, 0xef, 0x4f, 0xe6, 0x9d,
            0xe8, 0x25, 0xc0, 0x60,
        ];
        assert_eq!(
            encode_p2sh32_cashaddr("bchtest", &hash),
            "bchtest:pvch8mmxy0rtfrlarg7ucrxxfzds5pamg73h7370aa87d80gyhqxq7fqng6m6"
        );
        assert_eq!(
            encode_p2sh32_cashaddr("pref", &hash),
            "pref:pvch8mmxy0rtfrlarg7ucrxxfzds5pamg73h7370aa87d80gyhqxq4k9m7qf9"
        );
    }

    #[test]
    fn p2pkh_payout_matches_the_cashaddr_vector() {
        let address = "1BpEi6DfDAUFd7GtittLSdBeYJvcoaVggu"
            .parse::<Address<_>>()
            .unwrap()
            .assume_checked();
        assert_eq!(
            encode_payout_address(&address, BchShareNetwork::Mainnet).unwrap(),
            "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a"
        );
    }

    #[test]
    fn p2sh_payout_matches_the_cashaddr_vector() {
        let address = "3CWFddi6m4ndiGyKqzYvsFYagqDLPVMTzC"
            .parse::<Address<_>>()
            .unwrap()
            .assume_checked();
        assert_eq!(
            encode_payout_address(&address, BchShareNetwork::Mainnet).unwrap(),
            "bitcoincash:ppm2qsznhks23z7629mms6s4cwef74vcwvn0h829pq"
        );
    }

    #[test]
    fn witness_payout_has_no_cashaddr_encoding() {
        let address = "tb1q3udk7r26qs32ltf9nmqrjaaa7tr55qmkk30q5d"
            .parse::<Address<_>>()
            .unwrap()
            .assume_checked();
        assert!(encode_payout_address(&address, BchShareNetwork::Chipnet).is_err());
    }

    #[test]
    fn round_trip_keeps_the_hash_and_prefix() {
        let hash = [0x22u8; 20];
        let address = BchShareAddress::new(BchShareNetwork::Chipnet, hash);
        let encoded = address.encode();
        assert!(encoded.starts_with("tp2pool:"));
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded, address);
        assert!(decoded.script_pubkey().is_p2pkh());
    }

    #[test]
    fn scalenet_share_address_round_trips_under_sp2pool() {
        let address = BchShareAddress::new(BchShareNetwork::Scalenet, [0x44u8; 20]);
        let encoded = address.encode();
        assert!(encoded.starts_with("sp2pool:"), "{encoded}");
        assert_eq!(decode(&encoded).unwrap(), address);
        assert!(parse(&encoded, BchShareNetwork::Chipnet).is_err());
    }

    /// Scalenet pays BCHN's test network CashAddr, as chipnet does.
    #[test]
    fn scalenet_payout_uses_the_bchtest_prefix() {
        let payout = Address::p2pkh(
            PubkeyHash::from_byte_array([0x44u8; 20]),
            bitcoin::Network::Testnet,
        );
        let encoded = encode_payout_address(&payout, BchShareNetwork::Scalenet).unwrap();
        assert!(encoded.starts_with("bchtest:q"), "{encoded}");
    }

    #[test]
    fn changed_character_fails_checksum() {
        let encoded = BchShareAddress::new(BchShareNetwork::Mainnet, [0x11; 20]).encode();
        let mut broken = encoded.into_bytes();
        let last = broken.len() - 1;
        broken[last] = if broken[last] == b'q' { b'p' } else { b'q' };
        let broken = String::from_utf8(broken).unwrap();
        let error = decode(&broken).unwrap_err();
        assert!(error.to_string().contains("checksum"));
    }

    #[test]
    fn payout_prefix_is_rejected() {
        let error = decode("bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a").unwrap_err();
        assert!(error.to_string().contains("payout"));
    }

    #[test]
    fn bitcoin_share_address_is_rejected() {
        let error = decode("sp2pool1pvmde7zkgeg9qqcpsy7e6g3w6dm3d7mqwqnudcmuedk6wt8gwgkls4zffd6")
            .unwrap_err();
        assert!(error.to_string().contains("prefix"));
    }

    /// The CashAddr specification's 20-byte hash, as the payout decoder in
    /// the config crate tests it.
    const SPECIFICATION_HASH: [u8; 20] = [
        0xf5, 0xbf, 0x48, 0xb3, 0x97, 0xda, 0xe7, 0x0b, 0xe8, 0x2b, 0x3c, 0xca, 0x47, 0x93, 0xf8,
        0xeb, 0x2b, 0x6c, 0xda, 0xc9,
    ];

    #[test]
    fn encodes_a_mainnet_public_key_hash_payout() {
        assert_eq!(
            encode_cashaddr(
                "bitcoincash",
                CashAddrType::PayToPublicKeyHash,
                &SPECIFICATION_HASH
            ),
            "bitcoincash:qr6m7j9njldwwzlg9v7v53unlr4jkmx6eylep8ekg2"
        );
    }

    #[test]
    fn encodes_a_chipnet_script_hash_payout() {
        assert_eq!(
            encode_cashaddr(
                "bchtest",
                CashAddrType::PayToScriptHash,
                &SPECIFICATION_HASH
            ),
            "bchtest:pr6m7j9njldwwzlg9v7v53unlr4jkmx6eyvwc0uz5t"
        );
    }

    /// The hash of the CashTokens specification's token-aware CashAddr test
    /// vectors.
    const TOKEN_VECTOR_HASH: [u8; 20] = [
        0xfc, 0x91, 0x6f, 0x21, 0x3a, 0x3d, 0x7f, 0x13, 0x69, 0x31, 0x3d, 0x5f, 0xa3, 0x0f, 0x61,
        0x68, 0xf9, 0x44, 0x6a, 0x2d,
    ];

    #[test]
    fn encodes_the_token_aware_public_key_hash_vectors() {
        let encode = |prefix| {
            encode_token_aware_cashaddr(
                prefix,
                CashAddrType::PayToPublicKeyHash,
                &TOKEN_VECTOR_HASH,
            )
        };
        assert_eq!(
            encode("bitcoincash"),
            "bitcoincash:zr7fzmep8g7h7ymfxy74lgc0v950j3r295z4y4gq0v"
        );
        assert_eq!(
            encode("bchtest"),
            "bchtest:zr7fzmep8g7h7ymfxy74lgc0v950j3r295x8qj2hgs"
        );
        assert_eq!(
            encode("bchreg"),
            "bchreg:zr7fzmep8g7h7ymfxy74lgc0v950j3r295umknfytk"
        );
        assert_eq!(
            encode_cashaddr(
                "bitcoincash",
                CashAddrType::PayToPublicKeyHash,
                &TOKEN_VECTOR_HASH
            ),
            "bitcoincash:qr7fzmep8g7h7ymfxy74lgc0v950j3r2959lhtxxsl"
        );
    }

    #[test]
    fn encodes_a_token_aware_script_hash() {
        let hash = [
            0x7a, 0xe0, 0x4d, 0x57, 0xf5, 0x7b, 0x55, 0xd1, 0xe1, 0xbf, 0x05, 0xd3, 0xd6, 0xcd,
            0x0c, 0x7c, 0x5a, 0x84, 0x11, 0xc6,
        ];
        assert_eq!(
            encode_token_aware_cashaddr("bitcoincash", CashAddrType::PayToScriptHash, &hash),
            "bitcoincash:rpawqn2h74a4t50phuza84kdp3794pq3cct3k50p0y"
        );
    }

    #[test]
    fn chipnet_address_is_not_mainnet() {
        let encoded = BchShareAddress::new(BchShareNetwork::Chipnet, [0x33; 20]).encode();
        let error = parse(&encoded, BchShareNetwork::Mainnet).unwrap_err();
        assert!(error.to_string().contains("Chipnet"));
    }
}
