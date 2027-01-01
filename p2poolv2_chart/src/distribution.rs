// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Blocks chart tab's data: the window's blocks counted by the
//! operator name their coinbase tags claim, the rest of the network
//! beside them, the chart-ready slices those counts become, the node
//! software tally behind the nested ring, and the note printed under the
//! donut. Where it all goes on the canvas is decided in `donut`.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

/// Labeled slices the donut draws before the lowest ranks merge into
/// one "More Operators" bucket: the two label columns' measured
/// capacity at a readable row gap.
const DONUT_DRAWN_SLICES: usize = 30;
/// Operators required before any bucket appears at all: the drawn
/// budget plus the two lowest ranks it must hold, so one low-count
/// operator never becomes a bucket of its own.
const DONUT_BUCKET_FLOOR: usize = DONUT_DRAWN_SLICES + 2;
/// The rest of the network wears the network KPI tile's purple: the
/// same "not this sharechain" quantity the Network tile shows.
const DONUT_REST_COLOR: &str = "#8b5cf6";
/// Unknown slices take the neutral gray, which is honest (we cannot
/// say who mined them) and keeps gray off the two slices that mean
/// something.
const DONUT_UNKNOWN_COLOR: &str = "#565b60";
/// The bucket of merged low-rank operators wears its own blue, picked
/// outside the free hue region `donut_tag_color` hashes into and at a
/// saturation its fixed 0.66 cannot round to -- so a coinbase tag
/// claiming the operator name "More Operators" never lands on the
/// bucket's colour (tested by
/// `the_bucket_color_cannot_be_produced_by_donut_tag_color`).
const DONUT_BUCKET_COLOR: &str = "#4973df";
/// The free hue region of the slice palette: 183 degrees of wheel
/// after the arc the three KPI hues (widened by 40) occupy, inset a
/// degree at each end so quantisation to an 8-bit hex cannot push a
/// hue out of the region it was picked from.
const DONUT_FREE_HUE_START: f64 = 299.3;
const DONUT_FREE_HUE_SPAN: f64 = 183.0;
/// The saturation `donut_tag_color` fixes for every label: its
/// lightness varies, its saturation never does.
const DONUT_TAG_SAT: f64 = 0.66;
/// The node shade ramp: the Bitcoin Cash logo green (#0AC18E at
/// lightness 0.398) walked lighter by rank, in one hue and
/// saturation, so neighbouring slices part even before the seam shows.
const NODE_SHADE_HUE: f64 = 163.3;
const NODE_SHADE_SAT: f64 = 0.90;
const NODE_SHADE_DARK: f64 = 0.398;
const NODE_SHADE_LIGHT: f64 = 0.95;

/// What a slice stands for -- decided when the slice is built, never
/// read back off its label. `Claimed` is an operator name a coinbase
/// tag claimed; `Tagless` is the synthetic group of finds with no tag
/// to read (labelled "Unknown"): their coinbase carries none, or a node
/// that dropped the bodies of its old shares no longer has it; `Rest`
/// is the synthetic rest of network; `Bucket` is the merged tail of
/// low-rank operators. Two slices may print the same label (a tag may claim
/// "Unknown" or "Rest of network") and stay apart, because grouping,
/// ranking, colour and position all key on this kind instead of the
/// text. The declaration order is also the tie-break order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SliceKind {
    Claimed,
    Tagless,
    Rest,
    Bucket,
}

/// One operator group of the window's finds: the label the first find
/// wrote, how many finds it carries, the node software line of
/// that same first find when the tag has one, and what the group is.
#[derive(Clone, Debug, PartialEq)]
pub struct Slice {
    pub label: String,
    pub count: usize,
    pub node: Option<String>,
    pub kind: SliceKind,
}

/// Seconds between the network's blocks when it is not known: Bitcoin
/// Cash's ten minutes.
const DEFAULT_BLOCK_INTERVAL: f64 = 600.0;

/// How many blocks the whole network found in a window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NetworkBlocks {
    /// As many as the network's chain grew by.
    Counted(usize),
    /// Not counted: `count` is what to expect at one every `block_interval`
    /// seconds.
    Expected { count: usize, block_interval: f64 },
}

impl NetworkBlocks {
    /// The blocks to expect in `window_secs`, one at the least. Without a
    /// usable `block_interval` they come every ten minutes.
    pub fn expected(window_secs: u64, block_interval: Option<f64>) -> Self {
        let block_interval = block_interval
            .filter(|interval| *interval > 0.0)
            .unwrap_or(DEFAULT_BLOCK_INTERVAL);
        let count = (window_secs as f64 / block_interval).round_ties_even() as usize;
        Self::Expected {
            count: count.max(1),
            block_interval,
        }
    }

    fn count(self) -> usize {
        match self {
            Self::Counted(count) | Self::Expected { count, .. } => count,
        }
    }
}

/// Who found the blocks of a window: the `found` ones by the operators of
/// this pool, and beside them the rest of the `network`. `slices` has one row
/// per operator, then the rest.
#[derive(Clone, Debug, PartialEq)]
pub struct Distribution {
    pub(crate) network: NetworkBlocks,
    pub(crate) found: usize,
    pub(crate) slices: Vec<Slice>,
}

impl Distribution {
    /// The blocks the donut stands for: the network's, or the pool's own once
    /// it found more than were expected of the whole network.
    pub(crate) fn total(&self) -> usize {
        self.network.count().max(self.found)
    }

    /// Whether nothing in it is known: how many blocks the network found is a
    /// guess, and none of the pool's are among them.
    pub fn is_a_guess(&self) -> bool {
        self.found == 0 && matches!(self.network, NetworkBlocks::Expected { .. })
    }

    /// The note printed under the donut: what its blocks are and how the
    /// total is known. `when` is the window in words, "in the last day".
    pub fn note(&self, when: &str) -> String {
        let total = self.total();
        if total == 0 {
            return format!("No blocks {when}");
        }
        let found = match self.found {
            0 => "none found by the pool".to_string(),
            found => format!("{found} found by the pool"),
        };
        let rest = total - self.found;
        match self.network {
            NetworkBlocks::Counted(_) => format!(
                "{} {when} \u{b7} {found} \u{b7} {rest} by others",
                blocks(total)
            ),
            NetworkBlocks::Expected {
                count,
                block_interval,
            } if self.found <= count => format!(
                "About {} {when}, one every {block_interval} seconds \u{b7} {found} \u{b7} \
                 {rest} by others",
                blocks(total)
            ),
            NetworkBlocks::Expected { block_interval, .. } => format!(
                "{} found by the pool {when}, more than one every {block_interval} seconds \
                 \u{b7} blocks by others are not counted",
                blocks(total)
            ),
        }
    }
}

/// The word after a count of blocks.
pub(crate) fn block_word(count: usize) -> &'static str {
    if count == 1 { "block" } else { "blocks" }
}

/// The word after a count of operators.
pub(crate) fn operator_word(count: usize) -> &'static str {
    if count == 1 { "operator" } else { "operators" }
}

/// `count` blocks in words: "1 block", "2 blocks".
pub(crate) fn blocks(count: usize) -> String {
    format!("{count} {}", block_word(count))
}

/// `count` operators in words: "1 operator", "2 operators".
fn operators(count: usize) -> String {
    format!("{count} {}", operator_word(count))
}

/// A slice ready to draw: its kind, its derived colour, the node line
/// for the label's second line, and the bucket's own multi-line
/// breakdown in place of the default hover text.
#[derive(Clone, Debug, PartialEq)]
pub struct ChartSlice {
    pub label: String,
    pub count: usize,
    pub color: String,
    pub node: Option<String>,
    pub tooltip: Option<String>,
    pub kind: SliceKind,
}

/// One version line inside a node software of the tally: `line` the
/// full node line a tag wrote ("Knuth 1.7.0"), `count` the operators
/// whose first find in the window wrote that exact line, and `blocks`
/// the finds they carry (tooltip only).
#[derive(Clone, Debug, PartialEq)]
pub struct VersionRow {
    pub line: String,
    pub count: usize,
    pub blocks: usize,
}

/// One node software of the tally: `count` unique operators running
/// it, `blocks` the finds they claimed (tooltip only), `versions` the
/// full node lines those operators' first finds wrote, operators
/// descending (tooltip only), and whether a tag claimed a software
/// line at all -- false groups the slices no node line could name, true
/// a line the tag actually wrote, even when that line's first word is
/// itself "Unknown".
#[derive(Clone, Debug, PartialEq)]
pub struct NodeRow {
    pub name: String,
    pub count: usize,
    pub blocks: usize,
    pub claimed: bool,
    pub versions: Vec<VersionRow>,
}

/// The node donut's data: the operator total the ring's shares and
/// the hole's number compute against, one row per software ranked by
/// the operators running it.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeTally {
    pub operators: usize,
    pub nodes: Vec<NodeRow>,
}

/// A node software slice ready to draw: shade or gray colour and the
/// native tooltip that names both the operators and their finds.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeSlice {
    pub label: String,
    pub count: usize,
    pub color: String,
    pub tooltip: String,
}

/// Counts a window's blocks by the operator name their coinbase tags claim
/// ([`tag_operator`]), beside the rest of `network`, which this pool did not
/// find. `tags` has the tags of the blocks the pool found, as
/// `/found_blocks` writes them, newest block first, each with how many blocks
/// carry it; blocks without one group under the synthetic Unknown
/// ([`SliceKind::Tagless`]).
pub fn block_distribution<'tag>(
    tags: impl IntoIterator<Item = (Option<&'tag str>, usize)>,
    network: NetworkBlocks,
) -> Distribution {
    //* One operator, one slice: group the finds by kind and their tags' case-folded
    //* operator names, so a tag claiming "Unknown" or "Rest of network" never joins the
    //* synthetic group those names label; the first find's spelling and node line fill
    //* the whole group.
    let mut found = 0;
    let mut groups: HashMap<(SliceKind, String), Slice> =
        HashMap::with_capacity(DONUT_BUCKET_FLOOR);
    for (tag, count) in tags.into_iter().filter(|(_, count)| *count > 0) {
        found += count;
        let name = tag_operator(tag);
        let kind = if name.is_some() {
            SliceKind::Claimed
        } else {
            SliceKind::Tagless
        };
        let name = name.unwrap_or("Unknown");
        match groups.entry((kind, name.to_lowercase())) {
            Entry::Occupied(mut group) => group.get_mut().count += count,
            Entry::Vacant(entry) => {
                entry.insert(Slice {
                    label: name.to_string(),
                    count,
                    node: tag_node(tag).map(str::to_string),
                    kind,
                });
            }
        }
    }
    //* Rank the operators by count, ties by folded name then kind, then close the pie
    //* with the rest.
    let mut slices: Vec<Slice> = groups.into_values().collect();
    slices.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    slices.push(Slice {
        label: "Rest of network".to_string(),
        count: network.count().saturating_sub(found),
        node: None,
        kind: SliceKind::Rest,
    });
    Distribution {
        network,
        found,
        slices,
    }
}

/// The operator name a coinbase tag claims: the tag's second line
/// (the node joins its tag lines with " | "), or the whole string when
/// the tag is a bare signature with no lines to split; none when that line
/// is empty, as another program may leave it. Slices are
/// grouped by this alone, so a node's software line and chain id --
/// which change with every upgrade -- never split one operator's finds
/// into separate slices. The name comes back as the tag wrote it;
/// case folding for the chart happens in `block_distribution`.
fn tag_operator(tag: Option<&str>) -> Option<&str> {
    let tag = tag?;
    let mut parts = tag.split(" | ");
    let first = parts.next()?;
    let name = parts.next().unwrap_or(first);
    (!name.is_empty()).then_some(name)
}

/// The node software line a coinbase tag claims: the tag's third line
/// ("Knuth 1.7.0", "BCHN 29.2.1"), or None for a tag without one (a
/// bare signature, a tagless coinbase). The slice key stays the
/// operator name -- same operator, possibly several nodes -- so this
/// line only rides along for the label and tooltip.
fn tag_node(tag: Option<&str>) -> Option<&str> {
    let tag = tag?;
    if tag.is_empty() {
        return None;
    }
    let mut parts = tag.split(" | ");
    parts.next()?;
    parts.next()?;
    parts.next()
}

/// The chart-ready form of distribution slices: the kind picks the
/// colour -- every claimed operator its derived hash colour, the rest
/// of network the network KPI purple, the tagless group the neutral
/// gray, the bucket its own unreachable blue.
///
/// Operators rank by the block count they claimed and merge from the
/// lowest rank up into one "More Operators" segment, so the biggest
/// operators always keep their own slices. Only `SliceKind::Claimed`
/// slices rank: the tagless Unknown and the rest of network are never
/// merged, and a tag claiming either name ranks as the operator it
/// is. The bucket exists only once there are `DONUT_BUCKET_FLOOR`
/// operators (one low-count operator never becomes a bucket of its
/// own), and from there the cap is enforced at `DONUT_DRAWN_SLICES`
/// labels. The bucket is named after its contents, not "Others": a
/// coinbase tag may claim the operator name "Others" and then two
/// slices would carry the same label -- the kind keeps them apart,
/// and `DONUT_BUCKET_COLOR` keeps their colours apart. It carries the
/// full per-operator breakdown in its native tooltip, so no slice is
/// ever silent. Unknown keeps its own gray label, and the rest of
/// network is never counted against the budget: it is the window's
/// largest slice and the baseline the donut is read against. Merged
/// operators fall after every kept one, so the bucket lands just
/// before the `SliceKind::Rest` slice -- whatever labels other slices
/// claim -- ring order intact.
pub fn donut_slices(raw_slices: &[Slice], total: usize) -> Vec<ChartSlice> {
    //* Rank the claimed operators by block count: only they ever merge.
    let mut ranked: Vec<&Slice> = raw_slices
        .iter()
        .filter(|slice_| slice_.kind == SliceKind::Claimed)
        .collect();
    ranked.sort_by_key(|slice_| Reverse(slice_.count));
    let mut rank: HashMap<&str, usize> = HashMap::with_capacity(ranked.len());
    for (index, slice_) in ranked.iter().enumerate() {
        rank.insert(&slice_.label, index);
    }
    let spilled = ranked.len() >= DONUT_BUCKET_FLOOR;
    //* Walk the raw slices in ring order; past-budget ranks contribute lines to the bucket.
    let mut slices: Vec<ChartSlice> = Vec::with_capacity(raw_slices.len() + 1);
    let mut parts: Vec<String> = Vec::new();
    let mut merged_count = 0;
    for slice_ in raw_slices {
        let label = &slice_.label;
        let merged = spilled
            && slice_.kind == SliceKind::Claimed
            && rank
                .get(label.as_str())
                .is_some_and(|index| *index >= DONUT_DRAWN_SLICES);
        if merged {
            parts.push(format!(
                "{label}: {} ({:.1}%){}",
                slice_.count,
                slice_.count as f64 * 100.0 / total as f64,
                match slice_.node.as_deref() {
                    Some(node) => format!(" \u{b7} {node}"),
                    None => String::new(),
                }
            ));
            merged_count += slice_.count;
        } else {
            //* The kind picks the colour, so a label a tag claims can never wear a
            //* synthetic slice's colour (or the other way round).
            let color = match slice_.kind {
                SliceKind::Rest => DONUT_REST_COLOR.to_string(),
                SliceKind::Tagless => DONUT_UNKNOWN_COLOR.to_string(),
                SliceKind::Bucket => DONUT_BUCKET_COLOR.to_string(),
                SliceKind::Claimed => donut_tag_color(label),
            };
            slices.push(ChartSlice {
                label: label.clone(),
                count: slice_.count,
                color,
                node: slice_.node.clone(),
                tooltip: None,
                kind: slice_.kind,
            });
        }
    }
    //* Insert the bucket just before the rest of network, the only slice after the small ones.
    if !parts.is_empty() {
        let position = slices
            .iter()
            .position(|slice_| slice_.kind == SliceKind::Rest)
            .unwrap_or(slices.len());
        slices.insert(
            position,
            ChartSlice {
                label: "More Operators".to_string(),
                count: merged_count,
                color: DONUT_BUCKET_COLOR.to_string(),
                node: None,
                tooltip: Some(format!(
                    "{} smallest operators\n{}",
                    parts.len(),
                    parts.join("\n")
                )),
                kind: SliceKind::Bucket,
            },
        );
    }
    slices
}

/// The node donut's data from the operator donut's own slices: this
/// pool's finds -- every slice but the rest of the network, which no
/// tag attributes to a node -- grouped by the software their node
/// lines claim. The tally counts unique operators, not finds: each
/// raw slice is one operator, so a software's count is how many
/// operators ran it, and the "Unknown" slice counts as the one
/// operator it stands for. The grouping takes the node line's first
/// word -- "Knuth" from "Knuth 1.7.0", "BCHN" from "BCHN 29.2.1" --
/// so the version and node label, which change with every upgrade,
/// never split one software into two slices; a slice whose tag has no
/// line groups under Unknown, keyed apart from a line that claims
/// that same word. The finds ride along for the slice tooltips alone,
/// and so does the version breakdown: for each software, every full
/// node line its operators' first finds in the window wrote, with the
/// operators and finds that line carries, ranked operators descending
/// then the line case-folded -- the unclaimed group, having no line,
/// gets none.
pub fn node_tally(slices: &[Slice]) -> NodeTally {
    //* Group every slice but the rest of network by its node line's first word,
    //* the claim flag keeping "no line claimed" apart from a line naming that word.
    let mut counts: HashMap<(bool, String), usize> = HashMap::with_capacity(slices.len());
    let mut blocks: HashMap<(bool, String), usize> = HashMap::with_capacity(slices.len());
    //* Beside the software's first word, tally each full node line separately, so the
    //* hover can show which versions ran the software inside the window.
    let mut versions: HashMap<(bool, String), HashMap<String, (usize, usize)>> =
        HashMap::with_capacity(slices.len());
    for slice_ in slices
        .iter()
        .filter(|slice_| slice_.kind != SliceKind::Rest)
    {
        let claimed = slice_.node.is_some();
        let line = slice_.node.as_deref().unwrap_or("Unknown");
        let name = line.split(' ').next().unwrap_or("Unknown").to_string();
        let key = (claimed, name);
        *counts.entry(key.clone()).or_insert(0) += 1;
        *blocks.entry(key.clone()).or_insert(0) += slice_.count;
        if claimed {
            let entry = versions
                .entry(key)
                .or_default()
                .entry(line.to_string())
                .or_insert((0, 0));
            entry.0 += 1;
            entry.1 += slice_.count;
        }
    }
    if counts.is_empty() {
        return NodeTally {
            operators: 0,
            nodes: Vec::new(),
        };
    }
    //* Rank the software by the operators running it; the exact name breaks case-folded
    //* ties and the claim flag breaks the rest, so hash-map iteration order never
    //* reaches the chart.
    let mut keys: Vec<(bool, String)> = counts.keys().cloned().collect();
    keys.sort_by(|left, right| {
        counts[right]
            .cmp(&counts[left])
            .then_with(|| left.1.to_lowercase().cmp(&right.1.to_lowercase()))
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.0.cmp(&right.0))
    });
    //* Rank each software's version lines the same way -- operators descending, the
    //* line case-folded -- so the hover lists them in a stable order too.
    let nodes = keys
        .into_iter()
        .map(|(claimed, name)| {
            let mut lines: Vec<VersionRow> = versions
                .get(&(claimed, name.clone()))
                .map(|by_line| {
                    by_line
                        .iter()
                        .map(|(line, &(count, blocks))| VersionRow {
                            line: line.clone(),
                            count,
                            blocks,
                        })
                        .collect()
                })
                .unwrap_or_default();
            lines.sort_by(|left, right| {
                right
                    .count
                    .cmp(&left.count)
                    .then_with(|| left.line.to_lowercase().cmp(&right.line.to_lowercase()))
            });
            NodeRow {
                count: counts[&(claimed, name.clone())],
                blocks: blocks[&(claimed, name.clone())],
                name,
                claimed,
                versions: lines,
            }
        })
        .collect();
    NodeTally {
        operators: counts.values().sum(),
        nodes,
    }
}

/// The node software slices behind the nested ring: one slice per
/// software in `nodes` (unique operator count descending,
/// `node_tally`), Unknown carrying the ones no tag could name. The
/// count is operators, not finds: the arc, the slice's number and
/// share are all unique operators running that software, while the
/// finds each slice holds ride in its native tooltip, where a claimed
/// software also opens its version breakdown (the row's `versions`):
/// a `N versions` header, then one line per full node line the group's
/// operators wrote, with its operator and find counts. Slices take the
/// shade ramp (`node_shade`) for a software line a tag claimed and
/// the gray (`NodeRow::claimed` is false) for the group no line
/// could name, so a line claiming the word "Unknown" never wears the
/// synthetic group's gray, and the two groupings never read as the
/// same. Empty exactly when the window holds no find, which is when
/// the figure draws no ring at all.
pub fn node_slices(nodes: &[NodeRow], operator_total: usize) -> Vec<NodeSlice> {
    //* The shade ramp spans the claimed software only: the unclaimed group's gray spends no step.
    let colored_total = nodes
        .iter()
        .filter(|node| node.count > 0 && node.claimed)
        .count();
    let mut slices = Vec::with_capacity(nodes.len());
    let mut colored_rank = 0;
    for node in nodes.iter().filter(|node| node.count > 0) {
        let color = if node.claimed {
            let shade = node_shade(colored_rank, colored_total);
            colored_rank += 1;
            shade
        } else {
            DONUT_UNKNOWN_COLOR.to_string()
        };
        let share = node.count as f64 * 100.0 / operator_total as f64;
        let mut tooltip = format!(
            "{}: {} ({share:.1}%), {}",
            node.name,
            operators(node.count),
            blocks(node.blocks)
        );
        //* The unclaimed group says so, since a claimed "Unknown" would read the same;
        //* a claimed group instead opens its version breakdown -- the full node lines
        //* behind the software name (node_tally's rank), one line each so an upgrade
        //* inside the window stays visible.
        if !node.claimed {
            tooltip.push_str("\nno node software claimed");
        } else if !node.versions.is_empty() {
            let mut lines: Vec<String> = Vec::with_capacity(node.versions.len() + 1);
            lines.push(match node.versions.len() {
                1 => "1 version".to_string(),
                count => format!("{count} versions"),
            });
            for version in &node.versions {
                lines.push(format!(
                    "{}: {}, {}",
                    version.line,
                    operators(version.count),
                    blocks(version.blocks)
                ));
            }
            tooltip.push('\n');
            tooltip.push_str(&lines.join("\n"));
        }
        slices.push(NodeSlice {
            label: node.name.clone(),
            count: node.count,
            color,
            tooltip,
        });
    }
    slices
}

/// A stable colour for the slice name `label` (the operator a find's
/// tag claims): FNV-1a over its case-folded bytes picks a hue from
/// the free region and a lightness near mid, both fixed by the label
/// alone, so a range switch never reshuffles the palette. The
/// saturation is `DONUT_TAG_SAT`, so `DONUT_BUCKET_COLOR`'s own
/// saturation is a second reason the bucket colour is unreachable.
fn donut_tag_color(label: &str) -> String {
    //* FNV-1a over the folded label, one hash for every render of one name.
    let mut hash: u64 = 0xCBF29CE484222325;
    for byte in label.to_lowercase().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001B3);
    }
    //* Turn the hash into a hue inside the free region and a lightness near mid.
    let hue =
        (DONUT_FREE_HUE_START + (hash % 100_000) as f64 / 100_000.0 * DONUT_FREE_HUE_SPAN) % 360.0;
    let lightness = 0.54 + ((hash >> 8) % 1000) as f64 / 1000.0 * 0.10;
    let (red, green, blue) = hls_to_rgb(hue / 360.0, lightness, DONUT_TAG_SAT);
    hex_color(channel_byte(red), channel_byte(green), channel_byte(blue))
}

/// The node shade ramp's fill for its `rank`-th slice (0 = the
/// biggest) of `segments` sharing the ramp: the logo's green at the
/// first slice drifting to the palest family shade at the last,
/// walked as a straight line in Lab so every neighbouring pair sits
/// one equal perceptual step apart however many softwares the window
/// names. `segments` counts the coloured slices only (the caller
/// passes it without the gray Unknown, whose fixed colour spends no
/// step of the span). A lone slice takes the dark end, so a
/// one-software window still draws the logo's own green.
fn node_shade(rank: usize, segments: usize) -> String {
    let share = if segments <= 1 {
        0.0
    } else {
        rank as f64 / (segments - 1) as f64
    };
    //* Measure the ramp's two endpoints in Lab, once per call like the replica measures them at import.
    let first = srgb_to_lab_of(node_shade_rgb(NODE_SHADE_DARK));
    let last = srgb_to_lab_of(node_shade_rgb(NODE_SHADE_LIGHT));
    //* Interpolate the Lab walk, then round the far colour back to bytes.
    let lightness = first.0 + (last.0 - first.0) * share;
    let red_green = first.1 + (last.1 - first.1) * share;
    let yellow_blue = first.2 + (last.2 - first.2) * share;
    let (red, green, blue) = lab_to_srgb(lightness, red_green, yellow_blue);
    hex_color(red, green, blue)
}

/// The family colour at HLS `lightness`: the logo's hue and
/// saturation held fixed, only the lightness moving.
fn node_shade_rgb(lightness: f64) -> (i64, i64, i64) {
    let (red, green, blue) = hls_to_rgb(NODE_SHADE_HUE / 360.0, lightness, NODE_SHADE_SAT);
    (channel_byte(red), channel_byte(green), channel_byte(blue))
}

/// The D65 Lab triple of an sRGB colour given as 0-255 channels: the
/// space `node_shade`'s ramp measures distance in, so one step of the
/// ramp reads as one step of colour wherever it falls on the span.
fn srgb_to_lab_of(color: (i64, i64, i64)) -> (f64, f64, f64) {
    let (red, green, blue) = color;
    fn linear(channel: f64) -> f64 {
        let channel = channel / 255.0;
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }
    fn lab_curve(value: f64) -> f64 {
        if value > 0.008856 {
            value.powf(1.0 / 3.0)
        } else {
            7.787 * value + 16.0 / 116.0
        }
    }
    let linear_red = linear(red as f64);
    let linear_green = linear(green as f64);
    let linear_blue = linear(blue as f64);
    let x = (0.4124 * linear_red + 0.3576 * linear_green + 0.1805 * linear_blue) / 0.95047;
    let y = 0.2126 * linear_red + 0.7152 * linear_green + 0.0722 * linear_blue;
    let z = (0.0193 * linear_red + 0.1192 * linear_green + 0.9505 * linear_blue) / 1.08883;
    let curve_x = lab_curve(x);
    let curve_y = lab_curve(y);
    let curve_z = lab_curve(z);
    (
        116.0 * curve_y - 16.0,
        500.0 * (curve_x - curve_y),
        200.0 * (curve_y - curve_z),
    )
}

/// The sRGB channels (0-255, rounded) of a D65 Lab colour -- the
/// inverse of `srgb_to_lab_of`, for the far end of a ramp step.
/// `red_green` is the a* axis (positive red, negative green),
/// `yellow_blue` the b* axis (positive yellow, negative blue).
fn lab_to_srgb(lightness: f64, red_green: f64, yellow_blue: f64) -> (i64, i64, i64) {
    fn lab_curve_inverse(curve: f64) -> f64 {
        let cubed = curve.powf(3.0);
        if cubed > 0.008856 {
            cubed
        } else {
            (curve - 16.0 / 116.0) / 7.787
        }
    }
    fn gamma(value: f64) -> i64 {
        let value = value.clamp(0.0, 1.0);
        let channel = if value <= 0.0031308 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        channel_byte(channel)
    }
    let curve_y = (lightness + 16.0) / 116.0;
    let curve_x = curve_y + red_green / 500.0;
    let curve_z = curve_y - yellow_blue / 200.0;
    let x = lab_curve_inverse(curve_x) * 0.95047;
    let y = lab_curve_inverse(curve_y);
    let z = lab_curve_inverse(curve_z) * 1.08883;
    let linear_red = 3.2406 * x - 1.5372 * y - 0.4986 * z;
    let linear_green = -0.9689 * x + 1.8758 * y + 0.0415 * z;
    let linear_blue = 0.0557 * x - 0.2040 * y + 1.0570 * z;
    (gamma(linear_red), gamma(linear_green), gamma(linear_blue))
}

/// The replica's port of `colorsys.hls_to_rgb`: hue in turns,
/// lightness and saturation in 0..1, channels out in 0..1.
fn hls_to_rgb(hue: f64, lightness: f64, saturation: f64) -> (f64, f64, f64) {
    fn channel(m1: f64, m2: f64, hue: f64) -> f64 {
        //* The hue walks in whole turns, so the thirds below may sit below zero.
        let hue = hue.rem_euclid(1.0);
        if hue < 1.0 / 6.0 {
            m1 + (m2 - m1) * hue * 6.0
        } else if hue < 0.5 {
            m2
        } else if hue < 2.0 / 3.0 {
            m1 + (m2 - m1) * (2.0 / 3.0 - hue) * 6.0
        } else {
            m1
        }
    }
    if saturation == 0.0 {
        return (lightness, lightness, lightness);
    }
    let m2 = if lightness <= 0.5 {
        lightness * (1.0 + saturation)
    } else {
        lightness + saturation - (lightness * saturation)
    };
    let m1 = 2.0 * lightness - m2;
    (
        channel(m1, m2, hue + 1.0 / 3.0),
        channel(m1, m2, hue),
        channel(m1, m2, hue - 1.0 / 3.0),
    )
}

/// One colour channel of a 0..1 value as its 0-255 byte, rounded
/// half to even the way the replica rounds every colour byte.
fn channel_byte(value: f64) -> i64 {
    (value * 255.0).round_ties_even() as i64
}

/// Three already-rounded channels as the replica prints them.
fn hex_color(red: i64, green: i64, blue: i64) -> String {
    format!("#{red:02x}{green:02x}{blue:02x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A distribution slice in its raw form, of the given kind.
    fn slice(kind: SliceKind, label: &str, count: usize, node: Option<&str>) -> Slice {
        Slice {
            label: label.to_string(),
            count,
            node: node.map(str::to_string),
            kind,
        }
    }

    #[test]
    fn test_donut_tag_color_matches_the_replica_for_the_fixed_labels() {
        assert_eq!(donut_tag_color("CyberAshven"), "#d9d147");
        assert_eq!(donut_tag_color("More Operators"), "#da49a8");
        assert_eq!(donut_tag_color("Unknown"), "#dc5673");
        assert_eq!(donut_tag_color("Rest of network"), "#dd57cd");
    }

    #[test]
    fn test_donut_tag_color_folds_case_so_one_name_keeps_one_color() {
        assert_eq!(donut_tag_color("cashdragon"), "#d95e48");
        assert_eq!(donut_tag_color("CashDragon"), "#d95e48");
    }

    #[test]
    fn test_donut_tag_color_spreads_names_across_the_free_hue_region() {
        assert_eq!(donut_tag_color("Op00"), "#dc6452");
        assert_eq!(donut_tag_color("SoloMiner"), "#d78a3d");
        assert_eq!(donut_tag_color("Others"), "#d73e98");
        assert_eq!(donut_tag_color("Knuth"), "#7bdb4f");
        assert_eq!(donut_tag_color("BCHN"), "#dc55aa");
        assert_eq!(donut_tag_color("x"), "#df9863");
    }

    #[test]
    fn test_node_shade_walks_the_green_ramp_by_rank() {
        assert_eq!(node_shade(0, 1), "#0ac18e");
        assert_eq!(node_shade(0, 3), "#0ac18e");
        assert_eq!(node_shade(1, 3), "#93e0c1");
        assert_eq!(node_shade(2, 3), "#e7fef7");
        assert_eq!(node_shade(1, 2), "#e7fef7");
        assert_eq!(node_shade(4, 5), "#e7fef7");
        assert_eq!(node_shade(3, 4), "#e7fef7");
    }

    #[test]
    fn test_tag_operator_reads_the_second_line_of_a_tag() {
        assert_eq!(
            tag_operator(Some("P2Poolv2 | CyberAshven | BCHN 29.2.1 | a1")),
            Some("CyberAshven")
        );
    }

    #[test]
    fn test_tag_operator_returns_a_bare_signature_whole() {
        assert_eq!(tag_operator(Some("SoloMiner")), Some("SoloMiner"));
    }

    #[test]
    fn test_tag_operator_is_none_for_a_missing_or_empty_tag() {
        assert_eq!(tag_operator(None), None);
        assert_eq!(tag_operator(Some("")), None);
    }

    #[test]
    fn test_tag_node_reads_the_third_line_of_a_tag() {
        assert_eq!(
            tag_node(Some("P2Poolv2 | CyberAshven | BCHN 29.2.1 | a1")),
            Some("BCHN 29.2.1")
        );
    }

    #[test]
    fn test_tag_node_is_none_without_a_third_line() {
        assert_eq!(tag_node(Some("P2Poolv2 | CyberAshven")), None);
        assert_eq!(tag_node(Some("SoloMiner")), None);
        assert_eq!(tag_node(None), None);
    }

    #[test]
    fn test_tag_operator_is_none_when_its_line_is_empty() {
        assert_eq!(tag_operator(Some("P2Poolv2 |  | BCHN 29.2.1")), None);
    }

    #[test]
    fn test_block_distribution_groups_the_finds_by_operator() {
        let distribution = block_distribution(
            [
                (Some("P2Poolv2 | CyberAshven | BCHN 29.2.1 | a1"), 1),
                (Some("P2Poolv2 | cyberashven | BCHN 29.3.0 | a2"), 1),
                (Some("P2Poolv2 | SoloMiner | Knuth 1.7.0 | a3"), 1),
                (None, 1),
            ],
            NetworkBlocks::Counted(6),
        );
        assert_eq!(
            distribution.slices,
            vec![
                slice(SliceKind::Claimed, "CyberAshven", 2, Some("BCHN 29.2.1")),
                slice(SliceKind::Claimed, "SoloMiner", 1, Some("Knuth 1.7.0")),
                slice(SliceKind::Tagless, "Unknown", 1, None),
                slice(SliceKind::Rest, "Rest of network", 2, None),
            ]
        );
    }

    #[test]
    fn test_block_distribution_counts_the_finds_as_total_when_more_than_expected() {
        let distribution = block_distribution([(None, 10)], NetworkBlocks::expected(3_600, None));
        assert_eq!(distribution.total(), 10);
        assert_eq!(
            distribution.slices,
            vec![
                slice(SliceKind::Tagless, "Unknown", 10, None),
                slice(SliceKind::Rest, "Rest of network", 0, None)
            ]
        );
    }

    #[test]
    fn test_block_distribution_counts_an_empty_window_as_all_rest() {
        let distribution = block_distribution([], NetworkBlocks::Counted(6));
        assert_eq!(distribution.total(), 6);
        assert_eq!(
            distribution.slices,
            vec![slice(SliceKind::Rest, "Rest of network", 6, None)]
        );
    }

    #[test]
    fn test_block_distribution_adds_up_the_counts_of_an_operators_tags() {
        let distribution = block_distribution(
            [
                (Some("P2Poolv2 | CyberAshven | BCHN 29.2.1 | a1"), 4),
                (Some("P2Poolv2 | CyberAshven | BCHN 29.3.0 | a2"), 2),
                (None, 3),
            ],
            NetworkBlocks::Counted(10),
        );
        assert_eq!(
            distribution.slices,
            vec![
                slice(SliceKind::Claimed, "CyberAshven", 6, Some("BCHN 29.2.1")),
                slice(SliceKind::Tagless, "Unknown", 3, None),
                slice(SliceKind::Rest, "Rest of network", 1, None),
            ]
        );
    }

    #[test]
    fn test_block_distribution_leaves_out_a_tag_that_counts_nothing() {
        assert_eq!(
            block_distribution(
                [(Some("P2Poolv2 | Zero | BCHN 29.2.1"), 0), (None, 0)],
                NetworkBlocks::Counted(6)
            ),
            block_distribution([], NetworkBlocks::Counted(6))
        );
    }

    #[test]
    fn a_tag_claiming_unknown_does_not_merge_with_tagless_finds() {
        let distribution = block_distribution(
            [(Some("P2Poolv2 | Unknown | BCHN 29.2.1"), 1), (None, 1)],
            NetworkBlocks::Counted(6),
        );
        assert_eq!(
            distribution.slices,
            vec![
                slice(SliceKind::Claimed, "Unknown", 1, Some("BCHN 29.2.1")),
                slice(SliceKind::Tagless, "Unknown", 1, None),
                slice(SliceKind::Rest, "Rest of network", 4, None),
            ]
        );
    }

    #[test]
    fn the_expected_blocks_follow_the_window_and_the_interval() {
        assert_eq!(
            NetworkBlocks::expected(86_400, Some(60.0)),
            NetworkBlocks::Expected {
                count: 1_440,
                block_interval: 60.0
            }
        );
    }

    #[test]
    fn a_window_shorter_than_the_interval_expects_one_block() {
        assert_eq!(NetworkBlocks::expected(60, Some(600.0)).count(), 1);
    }

    #[test]
    fn a_missing_interval_is_ten_minutes() {
        assert_eq!(
            NetworkBlocks::expected(3_600, None),
            NetworkBlocks::expected(3_600, Some(600.0))
        );
    }

    #[test]
    fn an_interval_of_zero_is_ten_minutes() {
        assert_eq!(
            NetworkBlocks::expected(3_600, Some(0.0)),
            NetworkBlocks::expected(3_600, Some(600.0))
        );
    }

    #[test]
    fn a_negative_interval_is_ten_minutes() {
        assert_eq!(
            NetworkBlocks::expected(3_600, Some(-1.0)),
            NetworkBlocks::expected(3_600, Some(600.0))
        );
    }

    #[test]
    fn the_note_gives_a_counted_total_as_it_is() {
        let distribution = block_distribution([(None, 2)], NetworkBlocks::Counted(5));
        assert_eq!(
            distribution.note("in the last hour"),
            "5 blocks in the last hour \u{b7} 2 found by the pool \u{b7} 3 by others"
        );
    }

    #[test]
    fn the_note_says_when_the_pool_found_none() {
        let distribution = block_distribution([], NetworkBlocks::Counted(1));
        assert_eq!(
            distribution.note("in the last hour"),
            "1 block in the last hour \u{b7} none found by the pool \u{b7} 1 by others"
        );
    }

    #[test]
    fn the_note_of_a_window_without_blocks_counts_nothing() {
        let distribution = block_distribution([], NetworkBlocks::Counted(0));
        assert_eq!(
            distribution.note("in the last hour"),
            "No blocks in the last hour"
        );
    }

    #[test]
    fn the_note_calls_an_expected_total_about_right() {
        let distribution = block_distribution([(None, 1)], NetworkBlocks::expected(3_600, None));
        assert_eq!(
            distribution.note("in the last hour"),
            "About 6 blocks in the last hour, one every 600 seconds \u{b7} 1 found by the pool \
             \u{b7} 5 by others"
        );
    }

    #[test]
    fn the_note_claims_nothing_about_others_past_the_expected_total() {
        let distribution = block_distribution([(None, 7)], NetworkBlocks::expected(3_600, None));
        assert_eq!(
            distribution.note("in the last hour"),
            "7 blocks found by the pool in the last hour, more than one every 600 seconds \
             \u{b7} blocks by others are not counted"
        );
    }

    #[test]
    fn test_donut_slices_colors_operators_rest_and_unknown() {
        let raw = vec![
            slice(SliceKind::Claimed, "CyberAshven", 2, Some("BCHN 29.2.1")),
            slice(SliceKind::Claimed, "SoloMiner", 1, Some("Knuth 1.7.0")),
            slice(SliceKind::Tagless, "Unknown", 1, None),
            slice(SliceKind::Rest, "Rest of network", 2, None),
        ];
        let chart = donut_slices(&raw, 6);
        assert_eq!(chart.len(), 4);
        assert_eq!(chart[0].color, "#d9d147");
        assert_eq!(chart[0].node, Some("BCHN 29.2.1".to_string()));
        assert_eq!(chart[1].color, "#d78a3d");
        assert_eq!(chart[2].color, "#565b60");
        assert_eq!(chart[3].color, "#8b5cf6");
        assert_eq!(chart[3].tooltip, None);
    }

    #[test]
    fn test_donut_slices_merges_the_lowest_ranks_into_a_bucket_before_the_rest() {
        let mut raw: Vec<Slice> = (0..30)
            .map(|index| slice(SliceKind::Claimed, &format!("Op{index:02}"), 10, None))
            .collect();
        raw.push(slice(SliceKind::Claimed, "Op30", 2, None));
        raw.push(slice(SliceKind::Claimed, "Op31", 1, None));
        raw.push(slice(SliceKind::Rest, "Rest of network", 5, None));
        let chart = donut_slices(&raw, 100);
        assert_eq!(chart.len(), 32);
        assert_eq!(chart[0].label, "Op00");
        assert_eq!(chart[0].count, 10);
        assert_eq!(chart[0].color, "#dc6452");
        assert_eq!(chart[30].label, "More Operators");
        assert_eq!(chart[30].count, 3);
        assert_eq!(chart[30].color, DONUT_BUCKET_COLOR);
        assert_eq!(chart[30].kind, SliceKind::Bucket);
        assert_eq!(
            chart[30].tooltip,
            Some("2 smallest operators\nOp30: 2 (2.0%)\nOp31: 1 (1.0%)".to_string())
        );
        assert_eq!(chart[31].label, "Rest of network");
        assert_eq!(chart[31].count, 5);
        assert_eq!(chart[31].color, "#8b5cf6");
    }

    #[test]
    fn test_donut_slices_keeps_every_operator_below_the_floor() {
        let mut raw: Vec<Slice> = (0..5)
            .map(|index| {
                slice(
                    SliceKind::Claimed,
                    &format!("Op{index:02}"),
                    5 - index,
                    None,
                )
            })
            .collect();
        raw.push(slice(SliceKind::Rest, "Rest of network", 3, None));
        let chart = donut_slices(&raw, 20);
        assert_eq!(chart.len(), 6);
        assert_eq!(chart[4].label, "Op04");
        assert_eq!(chart[5].label, "Rest of network");
    }

    #[test]
    fn test_donut_slices_draws_thirty_one_operators_without_a_bucket() {
        let mut raw: Vec<Slice> = (0..31)
            .map(|index| slice(SliceKind::Claimed, &format!("Op{index:02}"), 10, None))
            .collect();
        raw.push(slice(SliceKind::Rest, "Rest of network", 5, None));
        let chart = donut_slices(&raw, 100);
        assert_eq!(chart.len(), 32);
        assert_eq!(chart[30].label, "Op30");
        assert_eq!(chart[31].label, "Rest of network");
    }

    #[test]
    fn a_tag_claiming_rest_of_network_is_ranked_and_nested_like_an_operator() {
        // Thirty-two ranked operators spill the bucket, and the tag claiming
        // "Rest of network" ranks among them as the lowest count, so it merges
        // instead of escaping the budget behind the synthetic rest's name.
        let mut raw: Vec<Slice> = (0..32)
            .map(|index| slice(SliceKind::Claimed, &format!("Op{index:02}"), 10, None))
            .collect();
        raw.push(slice(
            SliceKind::Claimed,
            "Rest of network",
            1,
            Some("BCHN 29.2.1"),
        ));
        raw.push(slice(SliceKind::Rest, "Rest of network", 5, None));
        let chart = donut_slices(&raw, 100);
        let bucket = chart
            .iter()
            .find(|chart_| chart_.kind == SliceKind::Bucket)
            .expect("the spilled operators merge into a bucket");
        assert!(
            bucket
                .tooltip
                .as_deref()
                .is_some_and(|tip| tip.contains("Rest of network: 1 (1.0%)"))
        );
        // The node line still nests it in the operator ring, while the
        // synthetic rest of network stays out of the tally entirely.
        let tally = node_tally(&[
            slice(
                SliceKind::Claimed,
                "Rest of network",
                3,
                Some("BCHN 29.2.1"),
            ),
            slice(SliceKind::Rest, "Rest of network", 5, None),
        ]);
        assert_eq!(tally.operators, 1);
        assert_eq!(
            tally.nodes,
            vec![NodeRow {
                name: "BCHN".to_string(),
                count: 1,
                blocks: 3,
                claimed: true,
                versions: vec![VersionRow {
                    line: "BCHN 29.2.1".to_string(),
                    count: 1,
                    blocks: 3,
                }],
            }]
        );
    }

    #[test]
    fn the_bucket_lands_before_the_real_rest_when_an_operator_claims_its_name() {
        let mut raw: Vec<Slice> = (0..31)
            .map(|index| slice(SliceKind::Claimed, &format!("Op{index:02}"), 10, None))
            .collect();
        raw.push(slice(SliceKind::Claimed, "More Operators", 20, None));
        raw.push(slice(SliceKind::Rest, "Rest of network", 5, None));
        let chart = donut_slices(&raw, 100);
        assert_eq!(chart.len(), 32);
        // The claimed name keeps its own slice and hashed colour, the bucket
        // follows it, and both sit before the real rest of network.
        assert_eq!(chart[29].label, "More Operators");
        assert_eq!(chart[29].kind, SliceKind::Claimed);
        assert_eq!(
            chart[29].color,
            donut_tag_color("More Operators"),
            "the claim keeps the colour the bucket used to wear"
        );
        assert_eq!(chart[30].label, "More Operators");
        assert_eq!(chart[30].kind, SliceKind::Bucket);
        assert_eq!(chart[30].color, DONUT_BUCKET_COLOR);
        assert_eq!(chart[31].label, "Rest of network");
        assert_eq!(chart[31].kind, SliceKind::Rest);
    }

    #[test]
    fn the_bucket_color_cannot_be_produced_by_donut_tag_color() {
        // donut_tag_color hashes every label into the free hue region
        // [DONUT_FREE_HUE_START, start + span) (wrapped mod 360), so a bucket
        // hue outside that region proves no label can ever hash to the bucket's
        // colour, however a tag spells the operator name.
        let free_start = DONUT_FREE_HUE_START;
        let free_end = (DONUT_FREE_HUE_START + DONUT_FREE_HUE_SPAN) % 360.0;
        let red = f64::from(u8::from_str_radix(&DONUT_BUCKET_COLOR[1..3], 16).expect("hex digits"));
        let green =
            f64::from(u8::from_str_radix(&DONUT_BUCKET_COLOR[3..5], 16).expect("hex digits"));
        let blue =
            f64::from(u8::from_str_radix(&DONUT_BUCKET_COLOR[5..7], 16).expect("hex digits"));
        let maximum = red.max(green).max(blue);
        let delta = maximum - red.min(green).min(blue);
        let hue = if maximum == red {
            60.0 * (((green - blue) / delta) % 6.0)
        } else if maximum == green {
            60.0 * ((blue - red) / delta + 2.0)
        } else {
            60.0 * ((red - green) / delta + 4.0)
        };
        let hue = (hue + 360.0) % 360.0;
        assert!(
            hue < free_start || hue >= free_end,
            "bucket hue {hue} must sit outside the free region \
             [{free_start}, {free_end}) `donut_tag_color` picks from"
        );
    }

    #[test]
    fn test_node_tally_counts_operators_not_finds() {
        let raw = vec![
            slice(SliceKind::Claimed, "Alpha", 2, Some("BCHN 29.2.1")),
            slice(SliceKind::Claimed, "Beta", 2, Some("BCHN 29.3.0")),
            slice(SliceKind::Tagless, "Unknown", 1, None),
            slice(SliceKind::Rest, "Rest of network", 6, None),
        ];
        let tally = node_tally(&raw);
        assert_eq!(tally.operators, 3);
        assert_eq!(
            tally.nodes,
            vec![
                NodeRow {
                    name: "BCHN".to_string(),
                    count: 2,
                    blocks: 4,
                    claimed: true,
                    versions: vec![
                        VersionRow {
                            line: "BCHN 29.2.1".to_string(),
                            count: 1,
                            blocks: 2,
                        },
                        VersionRow {
                            line: "BCHN 29.3.0".to_string(),
                            count: 1,
                            blocks: 2,
                        },
                    ],
                },
                NodeRow {
                    name: "Unknown".to_string(),
                    count: 1,
                    blocks: 1,
                    claimed: false,
                    versions: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn test_node_tally_groups_software_by_the_node_lines_first_word() {
        let raw = vec![
            slice(SliceKind::Claimed, "CyberAshven", 2, Some("BCHN 29.2.1")),
            slice(SliceKind::Claimed, "SoloMiner", 1, Some("Knuth 1.7.0")),
            slice(SliceKind::Tagless, "Unknown", 1, None),
            slice(SliceKind::Rest, "Rest of network", 2, None),
        ];
        let tally = node_tally(&raw);
        assert_eq!(tally.operators, 3);
        assert_eq!(
            tally.nodes,
            vec![
                NodeRow {
                    name: "BCHN".to_string(),
                    count: 1,
                    blocks: 2,
                    claimed: true,
                    versions: vec![VersionRow {
                        line: "BCHN 29.2.1".to_string(),
                        count: 1,
                        blocks: 2,
                    }],
                },
                NodeRow {
                    name: "Knuth".to_string(),
                    count: 1,
                    blocks: 1,
                    claimed: true,
                    versions: vec![VersionRow {
                        line: "Knuth 1.7.0".to_string(),
                        count: 1,
                        blocks: 1,
                    }],
                },
                NodeRow {
                    name: "Unknown".to_string(),
                    count: 1,
                    blocks: 1,
                    claimed: false,
                    versions: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn test_node_tally_is_empty_without_finds() {
        let tally = node_tally(&[slice(SliceKind::Rest, "Rest of network", 6, None)]);
        assert_eq!(tally.operators, 0);
        assert_eq!(tally.nodes, Vec::new());
    }

    #[test]
    fn test_node_slices_shades_software_and_grays_unknown() {
        let tally = NodeTally {
            operators: 3,
            nodes: vec![
                NodeRow {
                    name: "BCHN".to_string(),
                    count: 2,
                    blocks: 4,
                    claimed: true,
                    versions: vec![VersionRow {
                        line: "BCHN 29.2.1".to_string(),
                        count: 2,
                        blocks: 4,
                    }],
                },
                NodeRow {
                    name: "Unknown".to_string(),
                    count: 1,
                    blocks: 1,
                    claimed: false,
                    versions: Vec::new(),
                },
            ],
        };
        let slices = node_slices(&tally.nodes, tally.operators);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0].label, "BCHN");
        assert_eq!(slices[0].color, "#0ac18e");
        // One version under the singular header, right after the software's own line.
        assert_eq!(
            slices[0].tooltip,
            "BCHN: 2 operators (66.7%), 4 blocks\n1 version\nBCHN 29.2.1: 2 operators, 4 blocks"
        );
        assert_eq!(slices[1].label, "Unknown");
        assert_eq!(slices[1].color, "#565b60");
        assert_eq!(
            slices[1].tooltip,
            "Unknown: 1 operator (33.3%), 1 block\nno node software claimed"
        );
    }

    #[test]
    fn test_node_slices_is_empty_without_finds() {
        assert_eq!(node_slices(&[], 0), Vec::new());
    }

    #[test]
    fn test_node_tally_counts_each_version_line_separately() {
        let raw = vec![
            slice(SliceKind::Claimed, "Alpha", 1, Some("BCHN 29.3.0")),
            slice(SliceKind::Claimed, "Beta", 1, Some("BCHN 29.2.1")),
            slice(SliceKind::Claimed, "Gamma", 2, Some("BCHN 29.2.1")),
            slice(SliceKind::Claimed, "Delta", 1, Some("BCHN 29.1.0")),
        ];
        let tally = node_tally(&raw);
        // One software, three node lines: the lines sharing an operator
        // count break the tie case-folded, the busiest line ranks first,
        // and each line carries its own operators and finds.
        assert_eq!(
            tally.nodes,
            vec![NodeRow {
                name: "BCHN".to_string(),
                count: 4,
                blocks: 5,
                claimed: true,
                versions: vec![
                    VersionRow {
                        line: "BCHN 29.2.1".to_string(),
                        count: 2,
                        blocks: 3,
                    },
                    VersionRow {
                        line: "BCHN 29.1.0".to_string(),
                        count: 1,
                        blocks: 1,
                    },
                    VersionRow {
                        line: "BCHN 29.3.0".to_string(),
                        count: 1,
                        blocks: 1,
                    },
                ],
            }]
        );
    }

    #[test]
    fn test_node_slices_lists_every_version_line_under_a_plural_header() {
        let tally = NodeTally {
            operators: 4,
            nodes: vec![NodeRow {
                name: "BCHN".to_string(),
                count: 3,
                blocks: 7,
                claimed: true,
                versions: vec![
                    VersionRow {
                        line: "BCHN 29.2.1".to_string(),
                        count: 2,
                        blocks: 5,
                    },
                    VersionRow {
                        line: "BCHN 29.3.0".to_string(),
                        count: 1,
                        blocks: 2,
                    },
                ],
            }],
        };
        let slices = node_slices(&tally.nodes, tally.operators);
        assert_eq!(
            slices[0].tooltip,
            "BCHN: 3 operators (75.0%), 7 blocks\n2 versions\n\
             BCHN 29.2.1: 2 operators, 5 blocks\nBCHN 29.3.0: 1 operator, 2 blocks"
        );
    }

    #[test]
    fn a_node_line_claiming_unknown_does_not_merge_with_the_tagless_group() {
        let raw = vec![
            slice(SliceKind::Claimed, "OperatorX", 3, Some("Unknown 1.0")),
            slice(SliceKind::Tagless, "Unknown", 2, None),
            slice(SliceKind::Rest, "Rest of network", 5, None),
        ];
        let tally = node_tally(&raw);
        assert_eq!(tally.operators, 2);
        // Two groups both named "Unknown": the line a tag wrote, and the
        // group no line could name, split by the claim flag on a count tie.
        assert_eq!(
            tally.nodes,
            vec![
                NodeRow {
                    name: "Unknown".to_string(),
                    count: 1,
                    blocks: 2,
                    claimed: false,
                    versions: Vec::new(),
                },
                NodeRow {
                    name: "Unknown".to_string(),
                    count: 1,
                    blocks: 3,
                    claimed: true,
                    versions: vec![VersionRow {
                        line: "Unknown 1.0".to_string(),
                        count: 1,
                        blocks: 3,
                    }],
                },
            ]
        );
        let slices = node_slices(&tally.nodes, tally.operators);
        assert_eq!(slices[0].color, DONUT_UNKNOWN_COLOR);
        assert!(slices[0].tooltip.ends_with("\nno node software claimed"));
        assert_eq!(slices[1].color, node_shade(0, 1));
        // The claimed "Unknown" shows its own version breakdown instead,
        // keeping the two groups' hovers as distinct as their colours.
        assert_eq!(
            slices[1].tooltip,
            "Unknown: 1 operator (50.0%), 3 blocks\n1 version\nUnknown 1.0: 1 operator, 3 blocks"
        );
    }
}
