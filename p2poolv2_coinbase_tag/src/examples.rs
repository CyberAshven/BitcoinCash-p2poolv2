// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The shared examples of the coinbase tag, `coinbase-tag-examples.tsv`:
//! inputs, and the exact tag, chain line or check result that every program
//! that writes or reads the tag must give for them. Programs in other
//! languages keep a copy of the file, byte for byte, and read it the same
//! way.
//!
//! One example a line, its fields split by a tab. A line that starts with
//! `#` is a comment, and an empty line is skipped; a carriage return at the
//! end of a line is dropped. The first field is the kind, the second the
//! case in words:
//!
//! ```text
//! tag    <case> <operator> <subversion> <node label> <chain line> <tag>
//! job    <case> <prefix hex> <suffix hex> <extranonce bytes> <chain line>
//! check  <case> <tag> <chain line> <ok or bad>
//! ```
//!
//! - `tag`: the tag written for the operator name, the BIP 14 subversion of
//!   the node and the node label ([`crate::fit_coinbase_tag`]), on a share
//!   chain with the chain line given.
//! - `job`: the chain line read from the coinbase of a pool job, split
//!   around its extranonce ([`crate::job_chain_line`]); `<none>` when the job
//!   names no share chain.
//! - `check`: whether a declared tag names the share chain with the chain
//!   line given under the name rules ([`crate::check_coinbase_tag`]).
//!
//! A text field is written as is, but for three escapes: `\\` for a
//! backslash, `\t` for a tab and `\xHH` for any byte, two lower-case hex
//! digits; the separator 0x0F is `\x0f`. A name field is `<unset>` when the
//! name is not given at all, and empty when it is given empty.

use crate::TagNames;

/// The examples, as the file holds them.
pub const EXAMPLES: &str = include_str!("../coinbase-tag-examples.tsv");

/// A name field for a name not given at all.
const UNSET: &str = "<unset>";

/// A chain line field of a job that names no share chain.
const NO_CHAIN: &str = "<none>";

/// A `tag` example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagExample {
    /// The case, in words.
    pub case: String,
    /// The operator name, `None` when unset.
    pub operator: Option<String>,
    /// The subversion of the node, `None` when it reports none.
    pub subversion: Option<String>,
    /// The node label, `None` when unset.
    pub node_label: Option<String>,
    /// The chain line of the share chain.
    pub chain: Vec<u8>,
    /// The tag that must be written.
    pub tag: Vec<u8>,
}

impl TagExample {
    /// The names of the example, for [`crate::fit_coinbase_tag`].
    pub fn names(&self) -> TagNames<'_> {
        TagNames {
            operator: self.operator.as_deref(),
            subversion: self.subversion.as_deref(),
            node_label: self.node_label.as_deref(),
        }
    }
}

/// A `job` example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobExample {
    /// The case, in words.
    pub case: String,
    /// The coinbase from its version up to the extranonce.
    pub prefix: Vec<u8>,
    /// The coinbase from after the extranonce to its lock time.
    pub suffix: Vec<u8>,
    /// The bytes of the whole extranonce.
    pub extranonce: usize,
    /// The chain line that must be read, `None` when the job names no share
    /// chain.
    pub chain: Option<String>,
}

/// A `check` example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckExample {
    /// The case, in words.
    pub case: String,
    /// The data of the tag push.
    pub tag: Vec<u8>,
    /// The chain line of the share chain that checks it.
    pub chain: Vec<u8>,
    /// Whether the tag names that share chain under the name rules.
    pub attributed: bool,
}

/// Every example of the file, by kind, in the order of the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Examples {
    /// The `tag` examples.
    pub tags: Vec<TagExample>,
    /// The `job` examples.
    pub jobs: Vec<JobExample>,
    /// The `check` examples.
    pub checks: Vec<CheckExample>,
}

/// The examples of [`EXAMPLES`].
pub fn examples() -> Result<Examples, String> {
    parse(EXAMPLES)
}

/// The examples in `text`, in the format of `coinbase-tag-examples.tsv`.
/// The error names the line that cannot be read.
pub fn parse(text: &str) -> Result<Examples, String> {
    let mut examples = Examples::default();
    for (index, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        parse_line(line, &mut examples)
            .map_err(|reason| format!("line {}: {reason}", index + 1))?;
    }
    Ok(examples)
}

fn parse_line(line: &str, examples: &mut Examples) -> Result<(), String> {
    let fields: Vec<&str> = line.split('\t').collect();
    match fields.as_slice() {
        ["tag", case, operator, subversion, node_label, chain, tag] => {
            examples.tags.push(TagExample {
                case: case.to_string(),
                operator: name(operator)?,
                subversion: name(subversion)?,
                node_label: name(node_label)?,
                chain: unescape(chain)?,
                tag: unescape(tag)?,
            })
        }
        ["job", case, prefix, suffix, extranonce, chain] => examples.jobs.push(JobExample {
            case: case.to_string(),
            prefix: hex(prefix)?,
            suffix: hex(suffix)?,
            extranonce: extranonce
                .parse()
                .map_err(|_| format!("the extranonce bytes {extranonce:?} are not a number"))?,
            chain: (*chain != NO_CHAIN).then(|| chain.to_string()),
        }),
        ["check", case, tag, chain, result] => examples.checks.push(CheckExample {
            case: case.to_string(),
            tag: unescape(tag)?,
            chain: unescape(chain)?,
            attributed: match *result {
                "ok" => true,
                "bad" => false,
                other => return Err(format!("the check result {other:?} is neither ok nor bad")),
            },
        }),
        _ => return Err(format!("{line:?} is no example of a known kind")),
    }
    Ok(())
}

/// A name field: `None` for `<unset>`, else the text it escapes.
fn name(field: &str) -> Result<Option<String>, String> {
    if field == UNSET {
        return Ok(None);
    }
    String::from_utf8(unescape(field)?)
        .map(Some)
        .map_err(|_| format!("the name {field:?} is not UTF-8"))
}

/// The bytes a text field escapes.
pub fn unescape(field: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match rest {
            [b'\\', after @ ..] => {
                bytes.push(b'\\');
                rest = after;
            }
            [b't', after @ ..] => {
                bytes.push(b'\t');
                rest = after;
            }
            [b'x', high, low, after @ ..] => {
                bytes.push(hex_byte(*high, *low).ok_or_else(|| {
                    format!("{field:?} has an escape that is not two lower-case hex digits")
                })?);
                rest = after;
            }
            _ => return Err(format!("{field:?} has an unknown escape")),
        }
    }
    Ok(bytes)
}

/// `bytes` as a text field: printable ASCII as is, but for the backslash,
/// and every other byte escaped.
pub fn escape(bytes: &[u8]) -> String {
    let mut field = String::with_capacity(bytes.len());
    for &byte in bytes {
        match byte {
            b'\\' => field.push_str("\\\\"),
            b'\t' => field.push_str("\\t"),
            b' '..=b'~' => field.push(char::from(byte)),
            _ => field.push_str(&format!("\\x{byte:02x}")),
        }
    }
    field
}

/// The bytes of a field of lower-case hex digits.
fn hex(field: &str) -> Result<Vec<u8>, String> {
    let digits = field.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return Err(format!("{field:?} is an odd count of hex digits"));
    }
    digits
        .chunks(2)
        .map(|pair| {
            hex_byte(pair[0], pair[1])
                .ok_or_else(|| format!("{field:?} is not lower-case hex digits"))
        })
        .collect()
}

fn hex_byte(high: u8, low: u8) -> Option<u8> {
    Some(hex_digit(high)? << 4 | hex_digit(low)?)
}

fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}
