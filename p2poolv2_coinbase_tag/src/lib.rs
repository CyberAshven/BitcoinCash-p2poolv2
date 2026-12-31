// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The coinbase tag of a P2Pool v2 share chain (`docs/stratum.md`, "The
//! coinbase tag"), with no dependency, so that every program that writes or
//! reads the tag follows one set of rules: the P2Pool node, and the Job
//! Declaration clients that mine on it.
//!
//! The tag is one data push of the coinbase scriptSig:
//! `P2Poolv2 0x0F <operator> 0x0F <node> 0x0F <chain>`. The byte 0x0F
//! separates the lines, as DATUM separates its primary and secondary tags,
//! so explorers that read DATUM tags split the push at 0x0F and show line 1,
//! the operator. Every line is written, so each keeps its position. Later
//! versions may add lines after the chain line, and a reader ignores the
//! lines it does not know.
//!
//! - The chain line names the share chain. The node computes it; a client
//!   that mines on the node copies it from the jobs of the node
//!   ([`job_chain_line`]), and never computes or configures it.
//! - The node line names the node software and version, from the BIP 14
//!   subversion of the node, then an optional label, within
//!   [`MAX_NODE_LINE_LENGTH`] characters.
//! - The operator line names the operator. It takes what the other lines
//!   leave of [`MAX_COINBASE_TAG_BYTES`], never less than
//!   [`MIN_OPERATOR_ROOM`], so it is the last line to be cut.
//!
//! Every name passes the same rules, so no address, email or URL is written
//! into a block: only letters, digits, spaces, `.`, `_` and `-`, which keeps
//! out `@`, `:` and `/`, and no long word that reads as an address pasted
//! without its prefix. A name never stops a program and never keeps the tag
//! off a block. Blanks (ASCII spaces, tabs and line breaks) and slashes at
//! its ends are dropped, a name too long for its line is cut to fit, and a
//! name that still breaks a rule is left out, each with a warning
//! ([`fit_coinbase_tag`]). An operator line left
//! without a name is [`UNKNOWN_OPERATOR`], and a node line left without
//! software or a label is [`UNKNOWN_NODE`].
//!
//! `coinbase-tag-examples.tsv` next to this crate gives the exact tag for a
//! set of inputs ([`examples`]); every program that writes or reads the tag
//! tests against it.

#![warn(clippy::unwrap_used)]

pub mod examples;

/// The first line of every coinbase tag, written by the software and never
/// configured.
pub const COINBASE_TAG_MARKER: &str = "P2Poolv2";

/// The byte between the lines of a coinbase tag, as DATUM separates its
/// primary and secondary tags.
pub const COINBASE_TAG_SEPARATOR: u8 = 0x0F;

/// The most bytes of a coinbase tag. P2Pool derives it from the 100-byte
/// scriptSig limit of Bitcoin Cash and the largest of every other push of
/// the coinbase it builds (`stratum/work/coinbase_tag.rs` in
/// `p2poolv2_lib`, which checks the two agree).
pub const MAX_COINBASE_TAG_BYTES: usize = 64;

/// The characters of the family part of the chain line: 20 bits of the
/// digest of the genesis share hash.
pub const SHARE_CHAIN_FAMILY_LENGTH: usize = 4;

/// The characters of the fork part of the chain line: 10 bits of the digest
/// of the protocol string.
pub const SHARE_CHAIN_FORK_LENGTH: usize = 2;

/// The characters of the chain line, five bits each, of
/// [`CASHADDR_CHARACTERS`].
pub const SHARE_CHAIN_ID_LENGTH: usize = SHARE_CHAIN_FAMILY_LENGTH + SHARE_CHAIN_FORK_LENGTH;

/// The separators between the marker, operator, node and chain lines.
const TAG_SEPARATORS: usize = 3;

/// The fewest characters the operator line always has room for. The node
/// line is held to what the tag leaves beside it, so a longer node software
/// name or version, or a label, takes room from the operator line only down
/// to this.
pub const MIN_OPERATOR_ROOM: usize = 24;

/// The most characters of the node line: what the tag leaves beside the
/// marker, the separators, [`MIN_OPERATOR_ROOM`] and the chain line, 23. The
/// node software takes what the label and the space before it leave.
pub const MAX_NODE_LINE_LENGTH: usize = MAX_COINBASE_TAG_BYTES
    - COINBASE_TAG_MARKER.len()
    - TAG_SEPARATORS
    - MIN_OPERATOR_ROOM
    - SHARE_CHAIN_ID_LENGTH;

/// The most characters of the label at the end of the node line.
pub const MAX_NODE_LABEL_LENGTH: usize = 8;

// A tag push stays one opcode and its data.
const _: () = assert!(MAX_COINBASE_TAG_BYTES <= 75);
// The longest label leaves the node software room on the node line.
const _: () = assert!(MAX_NODE_LABEL_LENGTH + 1 < MAX_NODE_LINE_LENGTH);

/// The operator line when no name is given to write: unset, empty,
/// `P2Poolv2` (the old default of P2Pool) or left out under the name rules.
/// Explorers that show line 1 then show it, never the node line.
pub const UNKNOWN_OPERATOR: &str = "Unknown";

/// The node line when the node reports no software the name rules take and
/// no label is given or the label is left out.
pub const UNKNOWN_NODE: &str = "Unknown";

/// A word this long or longer made only of base58, hex or CashAddr
/// characters breaks the name rules: it may be an address pasted without its
/// prefix. A program that makes names keeps every word shorter than this.
pub const ADDRESS_LIKE_WORD_LENGTH: usize = 20;

/// The base58 alphabet of legacy addresses and keys: no `0`, `O`, `I` or
/// `l`.
const BASE58_CHARACTERS: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// The bech32 alphabet of CashAddr payloads, in lower case, five bits a
/// character. CashAddr is written in either case, so a word is compared in
/// lower case. The chain line of the coinbase tag is written in it too.
pub const CASHADDR_CHARACTERS: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// The longest coinbase scriptSig Bitcoin Cash takes.
const MAX_SCRIPT_SIG_BYTES: usize = 100;

/// The bytes of a coinbase before its scriptSig: the version, the count of
/// its one input, the null outpoint and the one-byte length of a scriptSig
/// of at most 100 bytes.
const SCRIPT_SIG_OFFSET: usize = 4 + 1 + 36 + 1;

/// The largest push whose length is its own opcode.
const MAX_DIRECT_PUSH: u8 = 0x4b;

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

/// A name as it is written into the coinbase tag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoinbaseName {
    /// The name written: trimmed and cut to fit, or empty when the name is
    /// left out.
    pub name: String,
    /// What was done to the name given and why, for a warning at start;
    /// `None` when it is written as given, the spaces and slashes at its
    /// ends aside.
    pub change: Option<String>,
}

/// Fit `name` into a line of the coinbase tag of at most `max_length`
/// characters. Blanks and slashes at its ends are dropped, so `/MyPool/`,
/// as pools often write their name in a coinbase, is `MyPool`. A longer
/// name is cut to `max_length` characters and the blanks the cut leaves at
/// its end are dropped. A name that then still breaks a rule, a character
/// other than letters, digits, spaces, `.`, `_` and `-` or an address-like
/// word, is left out: cutting cannot fix it. Nothing is refused.
pub fn fit_coinbase_name(name: &str, max_length: usize) -> CoinbaseName {
    let trimmed = trim_name(name);
    let cut = match trimmed.char_indices().nth(max_length) {
        Some((end, _)) => trimmed[..end].trim_end_matches(is_blank),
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

/// `name` without the blanks and slashes at its ends, as every line of the
/// tag is read: a program that decides what a name means before it is
/// fitted trims it the same way.
pub fn trim_name(name: &str) -> &str {
    name.trim_matches(|character: char| character == '/' || is_blank(character))
}

/// A blank dropped at the ends of a name and of the parts of a subversion:
/// the ASCII space, tab, line feed, vertical tab, form feed or carriage
/// return, the set of C `isspace`, so programs in every language drop the
/// same bytes. Other whitespace is a character the name rules refuse.
fn is_blank(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r')
}

/// The characters the operator line may take beside `node_line` and
/// `chain_line`: what they, the marker and the separators leave of
/// [`MAX_COINBASE_TAG_BYTES`]. It is never less than [`MIN_OPERATOR_ROOM`]
/// for a node line within [`MAX_NODE_LINE_LENGTH`] and a chain line of
/// [`SHARE_CHAIN_ID_LENGTH`].
pub fn operator_room(node_line: &str, chain_line: &[u8]) -> usize {
    room_beside(node_line, chain_line.len())
}

/// What `node_line` and a chain line of `chain_length` bytes leave the
/// operator line.
fn room_beside(node_line: &str, chain_length: usize) -> usize {
    MAX_COINBASE_TAG_BYTES
        .saturating_sub(COINBASE_TAG_MARKER.len() + TAG_SEPARATORS + node_line.len() + chain_length)
}

/// The operator line from the operator name `name`, fitted into `room`
/// characters by [`fit_coinbase_name`]. It is [`UNKNOWN_OPERATOR`] when the
/// name is unset, empty, `P2Poolv2` (the old default of P2Pool) or left out,
/// so the operator line always names someone and the node line never
/// stands in its position.
pub fn operator_line(name: Option<&str>, room: usize) -> CoinbaseName {
    let fitted = match name {
        Some(name) if trim_name(name) != COINBASE_TAG_MARKER => fit_coinbase_name(name, room),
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

/// The label at the end of the node line, fitted into
/// [`MAX_NODE_LABEL_LENGTH`] characters by [`fit_coinbase_name`]: empty when
/// it is unset or left out.
pub fn node_label_line(label: Option<&str>) -> CoinbaseName {
    label
        .map(|label| fit_coinbase_name(label, MAX_NODE_LABEL_LENGTH))
        .unwrap_or_default()
}

/// The characters the node software may take on the node line beside
/// `label` and the space before it.
pub fn software_room(label: &str) -> usize {
    if label.is_empty() {
        MAX_NODE_LINE_LENGTH
    } else {
        MAX_NODE_LINE_LENGTH.saturating_sub(label.len() + 1)
    }
}

/// The node software and version for the node line, from a BIP 14
/// `subversion` (`/Name:Version(comments)/`): the first user agent without
/// its comments, named as operators know it. BCHN
/// (`/Bitcoin Cash Node:29.2.1(EB32.0)/`) becomes `BCHN 29.2.1`, Knuth
/// `Knuth 1.7.0` and BCHD `BCHD 0.22.4`; other software keeps its own name.
///
/// A line longer than `room` characters keeps its version and cuts the name
/// before it. A line that breaks another name rule is left out, and the
/// reason is returned.
pub fn node_software_line(subversion: &str, room: usize) -> Result<String, String> {
    //* Take the first user agent, without its slashes and its comments.
    let agent = subversion
        .trim_matches(is_blank)
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default();
    let agent = agent
        .split('(')
        .next()
        .unwrap_or_default()
        .trim_matches(is_blank);
    //* Name the software as operators know it, followed by its version.
    let (name, version) = match agent.split_once(':') {
        Some((name, version)) => (
            software_name(name.trim_matches(is_blank)),
            version.trim_matches(is_blank),
        ),
        None => (software_name(agent), ""),
    };
    let line = fit_software(name, version, room);
    if line.is_empty() {
        return Err(format!("the subversion {subversion:?} names no software"));
    }
    check_coinbase_name(&line, room).map_err(|reason| format!("the node software {reason}"))?;
    Ok(line)
}

/// `name` and `version`, a space between them, within `room` characters.
/// When they do not fit, the name is cut so the version stays whole; when
/// the version alone leaves the name no room, the whole line is cut at
/// `room`. Blanks a cut leaves at an end are dropped.
fn fit_software(name: &str, version: &str, room: usize) -> String {
    let line = match (name.is_empty(), version.is_empty()) {
        (false, false) => format!("{name} {version}"),
        (true, _) => version.to_string(),
        (false, true) => name.to_string(),
    };
    if line.chars().count() <= room {
        return line;
    }
    let name_room = room.saturating_sub(version.chars().count() + 1);
    let cut_name: String = name.chars().take(name_room).collect();
    let cut_name = cut_name.trim_end_matches(is_blank);
    if !version.is_empty() && !cut_name.is_empty() {
        return format!("{cut_name} {version}");
    }
    line.chars()
        .take(room)
        .collect::<String>()
        .trim_end_matches(is_blank)
        .to_string()
}

/// The short name operators know a node software by.
fn software_name(name: &str) -> &str {
    if name.eq_ignore_ascii_case("Bitcoin Cash Node") {
        "BCHN"
    } else if name.eq_ignore_ascii_case("Knuth") {
        "Knuth"
    } else if name.eq_ignore_ascii_case("BCHD") {
        "BCHD"
    } else {
        name
    }
}

/// The node line: the node software, then the label after a space. Either
/// may be empty; with neither, the line is [`UNKNOWN_NODE`], so it is never
/// empty.
pub fn node_line(software: &str, label: &str) -> String {
    match (software.is_empty(), label.is_empty()) {
        (false, false) => format!("{software} {label}"),
        (true, false) => label.to_string(),
        (false, true) => software.to_string(),
        (true, true) => UNKNOWN_NODE.to_string(),
    }
}

/// The bytes of the tag with `operator`, `node_line` and `chain_line`, the
/// data of its push. Every line is written, empty or not.
pub fn coinbase_tag(operator: &str, node_line: &str, chain_line: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(
        COINBASE_TAG_MARKER.len()
            + TAG_SEPARATORS
            + operator.len()
            + node_line.len()
            + chain_line.len(),
    );
    bytes.extend_from_slice(COINBASE_TAG_MARKER.as_bytes());
    for line in [operator.as_bytes(), node_line.as_bytes(), chain_line] {
        bytes.push(COINBASE_TAG_SEPARATOR);
        bytes.extend_from_slice(line);
    }
    bytes
}

/// The names a coinbase tag is fitted from, as configured or reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TagNames<'a> {
    /// The operator name: `pool_signature` of a P2Pool node, or the pool
    /// name of a Job Declaration client. `None` when unset.
    pub operator: Option<&'a str>,
    /// The BIP 14 subversion the node reports, such as
    /// `/Bitcoin Cash Node:29.2.1(EB32.0)/`. `None` when it reports none.
    pub subversion: Option<&'a str>,
    /// The label at the end of the node line. `None` when unset.
    pub node_label: Option<&'a str>,
}

/// The name a [`TagChange`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagName {
    /// The operator name.
    Operator,
    /// The label of the node line.
    NodeLabel,
    /// The node software, from the subversion.
    NodeSoftware,
}

/// What was done to a name given for the tag, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagChange {
    /// The name it is about.
    pub name: TagName,
    /// What was done and why, for a warning at start.
    pub change: String,
}

/// The operator and node lines fitted from [`TagNames`] by
/// [`fit_coinbase_lines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedLines {
    /// The operator line to write.
    pub operator: String,
    /// The node line to write.
    pub node: String,
    /// What was done to the names given and why, for warnings at start.
    pub changes: Vec<TagChange>,
}

/// A coinbase tag fitted from [`TagNames`] by [`fit_coinbase_tag`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FittedCoinbaseTag {
    /// The operator line written.
    pub operator: String,
    /// The node line written.
    pub node: String,
    /// The bytes of the tag, the data of its push.
    pub bytes: Vec<u8>,
    /// What was done to the names given and why, for warnings at start.
    pub changes: Vec<TagChange>,
}

/// The coinbase tag from `names` and the chain line `chain_line`, with
/// every name under the name rules. The lines are fitted in this order, so
/// the operator line is the last one cut:
///
/// 1. the label, within [`MAX_NODE_LABEL_LENGTH`] characters;
/// 2. the node software, in what the label leaves of
///    [`MAX_NODE_LINE_LENGTH`] ([`node_software_line`]); the node line is
///    the software and the label, or [`UNKNOWN_NODE`] with neither;
/// 3. the operator line, in what the node line and the chain line leave of
///    [`MAX_COINBASE_TAG_BYTES`] ([`operator_room`]), or
///    [`UNKNOWN_OPERATOR`].
///
/// Nothing is refused and the tag is always written.
pub fn fit_coinbase_tag(names: TagNames<'_>, chain_line: &[u8]) -> FittedCoinbaseTag {
    let lines = fit_lines(names, chain_line.len());
    FittedCoinbaseTag {
        bytes: coinbase_tag(&lines.operator, &lines.node, chain_line),
        operator: lines.operator,
        node: lines.node,
        changes: lines.changes,
    }
}

/// The operator and node lines from `names`, as [`fit_coinbase_tag`] fits
/// them beside a chain line of [`SHARE_CHAIN_ID_LENGTH`] characters, the
/// length of every chain line ([`tag_chain_line`]). A client that mines on
/// a P2Pool node fits them at start, before the first job of the node gives
/// the chain line, and then writes the tag with [`coinbase_tag`].
pub fn fit_coinbase_lines(names: TagNames<'_>) -> FittedLines {
    fit_lines(names, SHARE_CHAIN_ID_LENGTH)
}

/// The lines from `names` beside a chain line of `chain_length` bytes, in
/// the order of [`fit_coinbase_tag`].
fn fit_lines(names: TagNames<'_>, chain_length: usize) -> FittedLines {
    let mut changes = Vec::new();
    let mut note = |name: TagName, change: Option<String>| {
        if let Some(change) = change {
            changes.push(TagChange { name, change });
        }
    };
    let label = node_label_line(names.node_label);
    note(TagName::NodeLabel, label.change);
    let software = match names.subversion {
        Some(subversion) => node_software_line(subversion, software_room(&label.name))
            .unwrap_or_else(|reason| {
                note(TagName::NodeSoftware, Some(reason));
                String::new()
            }),
        None => String::new(),
    };
    let node = node_line(&software, &label.name);
    let operator = operator_line(names.operator, room_beside(&node, chain_length));
    note(TagName::Operator, operator.change);
    FittedLines {
        operator: operator.name,
        node,
        changes,
    }
}

/// Whether `bytes` start with the `P2Poolv2` line and its separator, as
/// every coinbase tag does.
pub fn starts_with_marker_line(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(COINBASE_TAG_MARKER.as_bytes())
        .and_then(|rest| rest.first())
        == Some(&COINBASE_TAG_SEPARATOR)
}

/// Check `tag`, the data of a push that starts with the `P2Poolv2` line,
/// for a share chain with the chain line `chain_line`: within
/// [`MAX_COINBASE_TAG_BYTES`], an operator line and a node line under the
/// name rules, the node line within [`MAX_NODE_LINE_LENGTH`], the chain
/// line `chain_line`, and any later lines under the name rules.
///
/// The error says why explorers will not attribute the block to the share
/// chain, for a warning.
pub fn check_coinbase_tag(tag: &[u8], chain_line: &[u8]) -> Result<(), String> {
    if tag.len() > MAX_COINBASE_TAG_BYTES {
        return Err(format!(
            "its coinbase tag is {} bytes, more than {MAX_COINBASE_TAG_BYTES}",
            tag.len()
        ));
    }
    if !starts_with_marker_line(tag) {
        return Err(format!(
            "its coinbase tag does not start with the {COINBASE_TAG_MARKER} line"
        ));
    }
    let text = std::str::from_utf8(tag).map_err(|_| "its coinbase tag is not text".to_string())?;
    let mut lines = text.split(char::from(COINBASE_TAG_SEPARATOR));
    let (Some(_marker), Some(operator), Some(node), Some(chain)) =
        (lines.next(), lines.next(), lines.next(), lines.next())
    else {
        return Err(
            "its coinbase tag lacks the operator, node or chain line after the P2Poolv2 line"
                .to_string(),
        );
    };
    check_coinbase_name(operator, MAX_COINBASE_TAG_BYTES)
        .map_err(|reason| format!("its operator line {reason}"))?;
    check_coinbase_name(node, MAX_NODE_LINE_LENGTH)
        .map_err(|reason| format!("its node line {reason}"))?;
    if chain.as_bytes() != chain_line {
        return Err(format!(
            "its chain line {chain:?} names another share chain than this one, {}",
            String::from_utf8_lossy(chain_line)
        ));
    }
    lines.try_for_each(|line| {
        check_coinbase_name(line, MAX_COINBASE_TAG_BYTES)
            .map_err(|reason| format!("a later line of its coinbase tag {reason}"))
    })
}

/// The chain line of `data`, the data of a push, when it is a coinbase tag:
/// the `P2Poolv2` line, then the operator, node and chain lines, the chain
/// line [`SHARE_CHAIN_ID_LENGTH`] characters of [`CASHADDR_CHARACTERS`].
pub fn tag_chain_line(data: &[u8]) -> Option<&str> {
    if !starts_with_marker_line(data) {
        return None;
    }
    let chain = data.split(|byte| *byte == COINBASE_TAG_SEPARATOR).nth(3)?;
    if chain.len() != SHARE_CHAIN_ID_LENGTH
        || !chain.iter().all(|byte| CASHADDR_CHARACTERS.contains(byte))
    {
        return None;
    }
    std::str::from_utf8(chain).ok()
}

/// The chain line in the coinbase of a job of a pool, as a client that
/// mines on a P2Pool node copies it into the jobs it declares. The coinbase
/// is split around its whole extranonce of `extranonce` bytes, as Stratum V2
/// sends it: `prefix` from the version up to the extranonce, `suffix` from
/// after it to the lock time. The chain line is the one of the first data
/// push of the scriptSig that is a tag with a chain line ([`tag_chain_line`]).
///
/// `None` for a job without such a tag and for a coinbase that cannot be
/// read: one with other than one input, a scriptSig past 100 bytes, or a
/// prefix or suffix that does not hold the scriptSig it announces.
pub fn job_chain_line(prefix: &[u8], suffix: &[u8], extranonce: usize) -> Option<String> {
    //* A coinbase has one input; its scriptSig fits a one-byte length.
    if prefix.len() < SCRIPT_SIG_OFFSET || prefix[4] != 1 {
        return None;
    }
    let script_sig_len = usize::from(prefix[SCRIPT_SIG_OFFSET - 1]);
    if script_sig_len > MAX_SCRIPT_SIG_BYTES {
        return None;
    }
    let before = prefix.len() - SCRIPT_SIG_OFFSET;
    let after = script_sig_len
        .checked_sub(extranonce)?
        .checked_sub(before)?;
    //* The scriptSig as a miner completes it. The extranonce bytes are
    //* zeros here: a push that holds them keeps its size, and no tag is
    //* inside them.
    let mut script_sig = prefix[SCRIPT_SIG_OFFSET..].to_vec();
    script_sig.resize(before + extranonce, 0);
    script_sig.extend_from_slice(suffix.get(..after)?);
    script_pushes(&script_sig)
        .map_while(|push| push)
        .find_map(|data| tag_chain_line(data).map(str::to_string))
}

/// The data pushes of `script`, in order, with `None` for a push that runs
/// past its end: nothing after it can be told apart from its data. Any other
/// operation carries no data and is passed over.
fn script_pushes(script: &[u8]) -> impl Iterator<Item = Option<&[u8]>> {
    let mut at = 0;
    std::iter::from_fn(move || {
        while at < script.len() {
            let opcode = script[at];
            at += 1;
            let size = match opcode {
                1..=MAX_DIRECT_PUSH => Some(usize::from(opcode)),
                0x4c => read_size(script, &mut at, 1),
                0x4d => read_size(script, &mut at, 2),
                0x4e => read_size(script, &mut at, 4),
                _ => continue,
            };
            let data = size
                .and_then(|size| at.checked_add(size))
                .and_then(|end| script.get(at..end));
            match data {
                Some(data) => {
                    at += data.len();
                    return Some(Some(data));
                }
                None => {
                    at = script.len();
                    return Some(None);
                }
            }
        }
        None
    })
}

/// The little-endian size of `bytes` bytes at `at` in `script`, moving `at`
/// past it.
fn read_size(script: &[u8], at: &mut usize, bytes: usize) -> Option<usize> {
    let field = script.get(*at..at.checked_add(bytes)?)?;
    *at += bytes;
    Some(
        field
            .iter()
            .rev()
            .fold(0usize, |size, byte| (size << 8) | usize::from(*byte)),
    )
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
mod tests;
