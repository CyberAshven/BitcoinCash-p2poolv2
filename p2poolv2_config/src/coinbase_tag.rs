// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The name rules of the coinbase tag (`docs/stratum.md`, "The coinbase
//! tag").
//!
//! A node writes `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>` in the
//! signature push of each coinbase it builds, the way DATUM writes
//! `primary 0x0F secondary`. The operator line comes from
//! `[stratum] pool_signature`, the node line from the node software and
//! `[stratum] node_label`, and the chain line is computed from the share
//! chain (`p2poolv2_lib::stratum::work::coinbase_tag`). Every name that
//! goes on chain passes the same rules, so no address, email or URL is
//! written into a block: only
//! letters, digits, spaces, `.`, `_` and `-`, which keeps out `@`, `:` and
//! `/`, and no long word that reads as an address pasted without its prefix.
//!
//! A name never stops a node and never keeps its tag off a block. A name
//! too long for its line is cut to fit, and a name that breaks another
//! rule is left out, each with a warning at start
//! ([`fit_coinbase_name`]). An operator line left without a name is
//! [`UNKNOWN_OPERATOR`], and a node line left without software or a label
//! is [`UNKNOWN_NODE`], so no line but the chain line is ever empty.

/// The first line of every coinbase tag, written by the software and never
/// configured.
pub const COINBASE_TAG_MARKER: &str = "P2Poolv2";

/// The byte between the lines of a coinbase tag, as DATUM separates its
/// primary and secondary tags.
pub const COINBASE_TAG_SEPARATOR: u8 = 0x0F;

/// The most characters of the operator line, `pool_signature`.
pub const MAX_OPERATOR_LENGTH: usize = 24;

/// The operator line when `pool_signature` gives no name to write: unset,
/// empty, `P2Poolv2` (the old default), or left out under the name rules.
/// Explorers that show line 1 then show it, never the node line.
pub const UNKNOWN_OPERATOR: &str = "Unknown";

/// The node line when the node reports no software the name rules take and
/// `node_label` is unset or left out.
pub const UNKNOWN_NODE: &str = "Unknown";

/// The most characters of `node_label`. The node line has room for the
/// node software beside it; see `MAX_NODE_LINE_LENGTH` in
/// `p2poolv2_lib::stratum::work::coinbase_tag`.
pub const MAX_NODE_LABEL_LENGTH: usize = 8;

/// A word this long or longer made only of base58, hex or CashAddr
/// characters is refused: it may be an address pasted without its prefix.
const ADDRESS_LIKE_WORD_LENGTH: usize = 20;

/// The base58 alphabet of legacy addresses and keys: no `0`, `O`, `I` or
/// `l`.
const BASE58_CHARACTERS: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// The bech32 alphabet of CashAddr payloads, in lower case, five bits a
/// character. CashAddr is written in either case, so a word is compared in
/// lower case. The chain line of the coinbase tag is written in it too.
pub const CASHADDR_CHARACTERS: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// Check a name that goes into the coinbase tag against the name rules, at
/// most `max_length` characters.
///
/// The error says what broke a rule, for an operator to fix; the caller
/// names the setting.
pub fn check_coinbase_name(name: &str, max_length: usize) -> Result<(), String> {
    if let Some(character) = name
        .chars()
        .find(|character| !is_name_character(*character))
    {
        return Err(format!(
            "{name:?} has {character:?}: a coinbase name holds only letters, digits, spaces, '.', '_' and '-'"
        ));
    }
    if let Some(word) = name.split(' ').find(|word| is_address_like(word)) {
        return Err(format!(
            "{name:?} has the word {word:?}: {} characters of base58, hex or CashAddr alone may be an address, and no address goes on chain",
            word.len()
        ));
    }
    if name.len() > max_length {
        return Err(format!(
            "{name:?} is {} characters, more than the {max_length} allowed",
            name.len()
        ));
    }
    Ok(())
}

/// A configured name as it is written into the coinbase tag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoinbaseName {
    /// The name written: trimmed and cut to fit, or empty when the name is
    /// left out.
    pub name: String,
    /// What was done to the configured name and why, for a warning at
    /// start; `None` when it is written as configured, spaces at its ends
    /// aside.
    pub change: Option<String>,
}

/// Fit `name` into a line of the coinbase tag of at most `max_length`
/// characters. Spaces at its ends are dropped. A longer name is cut to
/// `max_length` characters and the spaces the cut leaves at its end are
/// dropped. A name that then still breaks a rule, a character other than
/// letters, digits, spaces, `.`, `_` and `-` or an address-like word, is
/// left out: cutting cannot fix it. Nothing is refused.
pub fn fit_coinbase_name(name: &str, max_length: usize) -> CoinbaseName {
    let trimmed = name.trim();
    let cut = match trimmed.char_indices().nth(max_length) {
        Some((end, _)) => trimmed[..end].trim_end(),
        None => trimmed,
    };
    if let Err(reason) = check_coinbase_name(cut, max_length) {
        return CoinbaseName {
            name: String::new(),
            change: Some(format!("{reason}; it is left out")),
        };
    }
    CoinbaseName {
        name: cut.to_string(),
        change: (cut != trimmed).then(|| {
            format!("{trimmed:?} is cut to {cut:?}, the {max_length} characters that fit")
        }),
    }
}

/// The operator line `pool_signature` gives, fitted by
/// [`fit_coinbase_name`]. It is [`UNKNOWN_OPERATOR`] when `pool_signature`
/// is unset, empty, `P2Poolv2` (the old default) or left out, so the
/// operator line always names someone and the node line never stands in
/// its position.
pub fn operator_line(pool_signature: Option<&str>) -> CoinbaseName {
    let fitted = match pool_signature {
        Some(name) if name.trim() != COINBASE_TAG_MARKER => {
            fit_coinbase_name(name, MAX_OPERATOR_LENGTH)
        }
        _ => CoinbaseName::default(),
    };
    if fitted.name.is_empty() {
        CoinbaseName {
            name: UNKNOWN_OPERATOR.to_string(),
            change: fitted.change,
        }
    } else {
        fitted
    }
}

/// The label `node_label` gives at the end of the node line, fitted by
/// [`fit_coinbase_name`]: empty when it is unset or left out.
pub fn node_label_line(node_label: Option<&str>) -> CoinbaseName {
    node_label
        .map(|label| fit_coinbase_name(label, MAX_NODE_LABEL_LENGTH))
        .unwrap_or_default()
}

fn is_name_character(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, ' ' | '.' | '_' | '-')
}

fn is_address_like(word: &str) -> bool {
    word.len() >= ADDRESS_LIKE_WORD_LENGTH
        && (word.bytes().all(|byte| BASE58_CHARACTERS.contains(&byte))
            || word.bytes().all(|byte| byte.is_ascii_hexdigit())
            || word
                .bytes()
                .all(|byte| CASHADDR_CHARACTERS.contains(&byte.to_ascii_lowercase())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_of_letters_digits_spaces_and_punctuation_passes() {
        assert_eq!(
            check_coinbase_name("My Pool_2.0-eu", MAX_OPERATOR_LENGTH),
            Ok(())
        );
    }

    #[test]
    fn an_empty_name_passes() {
        assert_eq!(check_coinbase_name("", MAX_OPERATOR_LENGTH), Ok(()));
    }

    #[test]
    fn a_name_of_the_longest_length_passes() {
        assert_eq!(
            check_coinbase_name("Longest-Operator-Name-24", MAX_OPERATOR_LENGTH),
            Ok(())
        );
    }

    #[test]
    fn an_email_is_refused() {
        let error = check_coinbase_name("pool@example.com", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("'@'"), "{error}");
    }

    #[test]
    fn a_cashaddr_with_its_prefix_is_refused() {
        let error = check_coinbase_name(
            "bitcoincash:qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
            MAX_OPERATOR_LENGTH,
        )
        .unwrap_err();
        assert!(error.contains("':'"), "{error}");
    }

    #[test]
    fn a_testnet_cashaddr_with_its_prefix_is_refused() {
        let error =
            check_coinbase_name("bchtest:qpm2qsznhks23z76", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("':'"), "{error}");
    }

    #[test]
    fn a_cashaddr_without_its_prefix_is_refused() {
        let error = check_coinbase_name(
            "qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
            MAX_OPERATOR_LENGTH,
        )
        .unwrap_err();
        assert!(error.contains("may be an address"), "{error}");
    }

    #[test]
    fn a_cashaddr_word_in_a_short_name_is_refused() {
        let error =
            check_coinbase_name("x qpzry9x8gf2tvdw0s3jn5", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("may be an address"), "{error}");
    }

    #[test]
    fn an_upper_case_cashaddr_word_is_refused() {
        let error = check_coinbase_name("QPZRY9X8GF2TVDW0S3JN54", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("may be an address"), "{error}");
    }

    #[test]
    fn a_base58_word_is_refused() {
        let error = check_coinbase_name("1A2b3C4d5E6f7G8h9J1k2M", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("may be an address"), "{error}");
    }

    #[test]
    fn a_hex_word_is_refused() {
        let error = check_coinbase_name("deadbeef00112233445566", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("may be an address"), "{error}");
    }

    #[test]
    fn a_base58_word_one_character_short_of_the_limit_passes() {
        assert_eq!(
            check_coinbase_name("1A2b3C4d5E6f7G8h9J1", MAX_OPERATOR_LENGTH),
            Ok(())
        );
    }

    #[test]
    fn a_name_over_the_length_is_refused() {
        let error =
            check_coinbase_name("This Pool Name Is Too Long", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("more than the 24 allowed"), "{error}");
    }

    #[test]
    fn a_label_over_its_length_is_refused() {
        let error = check_coinbase_name("node-label", MAX_NODE_LABEL_LENGTH).unwrap_err();
        assert!(error.contains("more than the 8 allowed"), "{error}");
    }

    #[test]
    fn a_slash_is_refused() {
        let error = check_coinbase_name("MyPool/1.0", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("'/'"), "{error}");
    }

    #[test]
    fn the_tag_separator_is_refused() {
        let error = check_coinbase_name("Pool\u{f}Other", MAX_OPERATOR_LENGTH).unwrap_err();
        assert!(error.contains("'\\u{f}'"), "{error}");
    }

    #[test]
    fn a_non_ascii_letter_is_refused() {
        assert!(check_coinbase_name("Pool\u{e9}", MAX_OPERATOR_LENGTH).is_err());
    }

    #[test]
    fn a_name_that_fits_is_written_as_configured() {
        assert_eq!(
            fit_coinbase_name("  My Pool  ", MAX_OPERATOR_LENGTH),
            CoinbaseName {
                name: "My Pool".to_string(),
                change: None
            }
        );
    }

    #[test]
    fn a_long_name_is_cut_to_fit() {
        let fitted = fit_coinbase_name("This Pool Name Is Too Long", MAX_OPERATOR_LENGTH);
        assert_eq!(fitted.name, "This Pool Name Is Too Lo");
        let change = fitted.change.unwrap();
        assert!(
            change.contains("is cut to \"This Pool Name Is Too Lo\""),
            "{change}"
        );
    }

    #[test]
    fn a_cut_drops_the_space_it_leaves_at_the_end() {
        assert_eq!(
            fit_coinbase_name("Twenty-Three-Characters Pool", MAX_OPERATOR_LENGTH).name,
            "Twenty-Three-Characters"
        );
    }

    #[test]
    fn a_long_label_is_cut_to_its_length() {
        assert_eq!(
            fit_coinbase_name("node-label", MAX_NODE_LABEL_LENGTH).name,
            "node-lab"
        );
    }

    #[test]
    fn a_character_past_the_cut_does_not_leave_the_name_out() {
        assert_eq!(
            fit_coinbase_name("Longest-Operator-Name-24 @home", MAX_OPERATOR_LENGTH).name,
            "Longest-Operator-Name-24"
        );
    }

    #[test]
    fn a_name_with_an_email_is_left_out() {
        let fitted = fit_coinbase_name("pool@example.com", MAX_OPERATOR_LENGTH);
        assert_eq!(fitted.name, "");
        let change = fitted.change.unwrap();
        assert!(
            change.contains("'@'") && change.ends_with("it is left out"),
            "{change}"
        );
    }

    #[test]
    fn a_cut_that_leaves_an_address_like_word_leaves_the_name_out() {
        let fitted = fit_coinbase_name(
            "qpm2qsznhks23z7629mms6s4cwef74vcwvy22gdx6a",
            MAX_OPERATOR_LENGTH,
        );
        assert_eq!(fitted.name, "");
        assert!(fitted.change.unwrap().contains("may be an address"));
    }

    #[test]
    fn a_non_ascii_name_is_left_out_without_a_panic() {
        let fitted = fit_coinbase_name(&"\u{e9}".repeat(30), MAX_OPERATOR_LENGTH);
        assert_eq!(fitted.name, "");
        assert!(fitted.change.is_some());
    }

    #[test]
    fn an_unset_pool_signature_gives_the_unknown_operator() {
        assert_eq!(operator_line(None).name, UNKNOWN_OPERATOR);
        assert_eq!(operator_line(None).change, None);
    }

    #[test]
    fn an_empty_pool_signature_gives_the_unknown_operator() {
        assert_eq!(operator_line(Some("  ")).name, UNKNOWN_OPERATOR);
    }

    #[test]
    fn the_old_default_pool_signature_gives_the_unknown_operator() {
        assert_eq!(operator_line(Some("P2Poolv2")).name, UNKNOWN_OPERATOR);
    }

    #[test]
    fn a_pool_signature_left_out_gives_the_unknown_operator_and_says_why() {
        let operator = operator_line(Some("bitcoincash:qpm2qsznhks23z76"));
        assert_eq!(operator.name, UNKNOWN_OPERATOR);
        assert!(operator.change.unwrap().contains("':'"));
    }

    #[test]
    fn a_pool_signature_is_the_operator_line() {
        assert_eq!(operator_line(Some("CyberAshven")).name, "CyberAshven");
    }

    #[test]
    fn an_unset_node_label_is_empty() {
        assert_eq!(node_label_line(None), CoinbaseName::default());
    }
}
