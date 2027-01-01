// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Blocks chart tab's donut, laid out for an SVG.
//!
//! It is what the replica's `chart.donut` draws: one slice per operator the
//! window's finds' coinbase tags claim, a leader-line label per slice
//! carrying its name, count and share, the window's block total in the hole,
//! and -- when the window holds finds -- the node software tally as a second
//! ring nested inside the hole with a four-line centre. [`Donut`] holds every
//! path, colour, position and text of it, so a dashboard only writes them in
//! its own markup.

use std::f64::consts::PI;

use crate::distribution::{
    ChartSlice, Distribution, NodeTally, SliceKind, block_word, blocks, donut_slices, node_slices,
    node_tally, operator_word,
};

/// Canvas the donut and its two label columns share.
pub const WIDTH: f64 = 720.0;
pub const HEIGHT: f64 = 240.0;
/// The ring's centre, on the canvas' middle with or without the nest
/// ring: both label columns then split the width evenly, and the row
/// gives the figure the same place on the card either way, so a window
/// with no find puts the plain donut exactly where the nested one was.
/// The replica's off-centre plain cx belongs to its /donutn
/// arrangement, where a node-donut miniature sits beside the figure;
/// the dashboards draw no miniature, so nothing needs the wide right column.
pub const CENTRE_X: f64 = 360.0;
const CENTRE_Y: f64 = 120.0;
const RING: f64 = 85.0;
const THICK: f64 = 34.0;
/// The operator band's outer and inner radii (mid +/- half the stroke).
const OUTER: f64 = RING + THICK / 2.0;
const INNER: f64 = RING - THICK / 2.0;
/// Leader-line radii, ordered start < bend < rail so every leg runs
/// outward: the line leaves the ring at OUTER + 3, runs level to a rail
/// outside the stroke and from there straight to the label's row, where it
/// stops a hair short of the text at the elbow. The lines of a side cross
/// that last gap in the order of their labels, so none crosses another.
const START_RADIUS: f64 = OUTER + 3.0;
const LABEL_OUT: f64 = RING + 24.0;
const RAIL: f64 = RING + THICK / 2.0 + 10.0;
const ELBOW: f64 = RING + 44.0;
/// Labels on one side keep at least this far apart while they fit, and
/// stay inside the canvas.
const LABEL_GAP: f64 = 26.0;
const LABEL_MIN_Y: f64 = 20.0;
const LABEL_MAX_Y: f64 = 228.0;
/// Labelled rows between which the ring's turn ramps: below FROM the
/// start is still 12 o'clock, by TO the operator band straddles it.
const ROTATE_FROM: f64 = 8.0;
const ROTATE_TO: f64 = 16.0;
/// Rows the wider column may hold before the start's crowd-nudge kicks in.
const MAX_COL_ROWS: usize = 16;
/// The nested node ring's band: four clear of the operator band's inner
/// edge so the two rings read as two, leaving a 46-unit hole for the total.
const NEST_OUTER: f64 = 64.0;
const NEST_INNER: f64 = 46.0;

/// What a dashboard says under a figure with a nest ring, whose slices have no
/// labels.
pub const NEST_NOTE: &str = "inner ring: the pool's operators by node software";

/// A line of text with the height it stands at.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
    pub y: String,
    pub text: String,
}

impl TextLine {
    fn new(y: f64, text: String) -> Self {
        Self {
            y: format!("{y:.1}"),
            text,
        }
    }
}

/// One slice of a ring.
#[derive(Clone, Debug, PartialEq)]
pub struct RingSlice {
    /// Its shape, the `d` of an SVG path.
    pub path: String,
    pub color: String,
    /// The operator or the node software it stands for.
    pub name: String,
    /// What it stands for, one fact to a line: its tooltip, and its row in
    /// the list that takes the place of tooltips and labels on a phone.
    pub text: String,
}

/// The name of an outer slice beside the ring, and the line that leads to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    /// The `points` of the leader line.
    pub leader: String,
    pub x: String,
    pub y: String,
    /// The `text-anchor` at `x`: a label right of the ring starts there, one
    /// left of it ends there.
    pub anchor: &'static str,
    pub name: String,
    /// The count and share, which follow the name.
    pub count: String,
}

/// The text in the hole, each line centred on [`CENTRE_X`].
#[derive(Clone, Debug, PartialEq)]
pub struct Hole {
    /// How many blocks the donut stands for, and the word for them.
    pub total: TextLine,
    pub unit: TextLine,
    /// How many operators the nest ring counts, and the word for them;
    /// absent with the ring.
    pub operators: Option<(TextLine, TextLine)>,
}

/// The donut of a window's blocks, laid out on a canvas of [`WIDTH`] by
/// [`HEIGHT`].
#[derive(Clone, Debug, PartialEq)]
pub struct Donut {
    /// The outer ring, clockwise: the blocks by operator, the rest of the
    /// network last.
    pub blocks: Vec<(RingSlice, Label)>,
    /// The ring nested in the hole: those operators by node software. Empty
    /// when the pool found none of the blocks.
    pub nodes: Vec<RingSlice>,
    pub hole: Hole,
}

impl Donut {
    pub fn new(distribution: &Distribution) -> Self {
        let total = distribution.total();
        let slices = donut_slices(&distribution.slices, total);
        let drawn: Vec<&ChartSlice> = slices.iter().filter(|slice_| slice_.count > 0).collect();
        let start = start_of(&drawn, total);
        let tally = node_tally(&distribution.slices);
        Self {
            blocks: block_ring(&drawn, total, start),
            nodes: node_ring(&tally, start),
            hole: Hole::new(total, tally.operators),
        }
    }

    /// The rings that are drawn, the outer one first: what each shows, and its
    /// slices.
    pub fn rings(&self) -> impl Iterator<Item = (&'static str, Vec<&RingSlice>)> {
        let blocks: Vec<&RingSlice> = self.blocks.iter().map(|(slice, _)| slice).collect();
        [
            ("Blocks by operator", blocks),
            ("Operators by node software", self.nodes.iter().collect()),
        ]
        .into_iter()
        .filter(|(_, slices)| !slices.is_empty())
    }
}

impl Hole {
    /// The text around the hole's middle: four lines when the nest ring counts
    /// `operators`, two larger ones when there are none and so no ring.
    fn new(total: usize, operators: usize) -> Self {
        let (total_y, unit_y) = if operators > 0 {
            (CENTRE_Y - 12.0, CENTRE_Y + 2.0)
        } else {
            (CENTRE_Y - 4.0, CENTRE_Y + 14.0)
        };
        Self {
            total: TextLine::new(total_y, total.to_string()),
            unit: TextLine::new(unit_y, block_word(total).to_string()),
            operators: (operators > 0).then(|| {
                (
                    TextLine::new(CENTRE_Y + 18.0, operators.to_string()),
                    TextLine::new(CENTRE_Y + 29.0, operator_word(operators).to_string()),
                )
            }),
        }
    }
}

/// Where the first of `drawn` starts: twelve o'clock, turned off any crowded
/// label column ([`ring_start`]).
fn start_of(drawn: &[&ChartSlice], total: usize) -> f64 {
    let mut mid_offsets = Vec::with_capacity(drawn.len());
    let mut sweep_cursor = 0.0;
    let mut drawn_labels = 0;
    let mut operator_span = 0.0;
    for slice_ in drawn {
        let sweep = slice_.count as f64 / total as f64 * 2.0 * PI;
        mid_offsets.push(sweep_cursor + sweep / 2.0);
        sweep_cursor += sweep;
        if slice_.kind != SliceKind::Rest {
            drawn_labels += 1;
            operator_span += sweep;
        }
    }
    ring_start(drawn_labels, operator_span, &mid_offsets)
}

/// A label before its column is spread: the leader's two inner points, the
/// side of the ring, and the height the slice wants it at.
struct Placement {
    start: (f64, f64),
    bend: (f64, f64),
    right: bool,
    want: f64,
    name: String,
    count: String,
}

/// The outer ring from `start`: each slice of `drawn` with its label.
fn block_ring(drawn: &[&ChartSlice], total: usize, start: f64) -> Vec<(RingSlice, Label)> {
    //* Give each drawn slice its arc, its tooltip and the place its label wants.
    let mut ring = Vec::with_capacity(drawn.len());
    let mut placements = Vec::with_capacity(drawn.len());
    let mut angle = start;
    for slice_ in drawn {
        let fraction = slice_.count as f64 / total as f64;
        let end = angle + fraction * 2.0 * PI;
        let share = fraction * 100.0;
        let mid = (angle + end) / 2.0;
        ring.push(RingSlice {
            path: ring_arc(CENTRE_X, CENTRE_Y, angle, end, OUTER, INNER),
            color: slice_.color.clone(),
            name: slice_.label.clone(),
            text: outer_tip(slice_, share),
        });
        placements.push(Placement {
            start: point_at(CENTRE_X, CENTRE_Y, mid, START_RADIUS),
            bend: point_at(CENTRE_X, CENTRE_Y, mid, LABEL_OUT),
            right: mid.cos() >= 0.0,
            want: CENTRE_Y + LABEL_OUT * mid.sin(),
            name: slice_.label.clone(),
            count: label_detail(slice_.count, share),
        });
        angle = end;
    }
    //* Spread the labels of each side, then join every slice with its own.
    let rows = label_rows(&placements);
    ring.into_iter()
        .zip(placements.into_iter().zip(rows))
        .map(|(slice, (placement, row))| (slice, placement.label_at(row)))
        .collect()
}

/// The height of each label of `placements`: the rows of either side spread
/// at the gap, lifted or compressed to stay inside the canvas.
fn label_rows(placements: &[Placement]) -> Vec<f64> {
    let mut rows = vec![0.0; placements.len()];
    for wants_right in [true, false] {
        let mut side: Vec<usize> = (0..placements.len())
            .filter(|index| placements[*index].right == wants_right)
            .collect();
        side.sort_by(|left, right| placements[*left].want.total_cmp(&placements[*right].want));
        let wants: Vec<f64> = side.iter().map(|index| placements[*index].want).collect();
        for (index, row) in side.into_iter().zip(place_rows(&wants)) {
            rows[index] = row;
        }
    }
    rows
}

impl Placement {
    /// The label at the height `row`: the leader leaves the ring, runs level to
    /// the rail and from there to that height, short of the text.
    fn label_at(self, row: f64) -> Label {
        let side = if self.right { 1.0 } else { -1.0 };
        let (start_x, start_y) = self.start;
        let (bend_x, bend_y) = self.bend;
        let rail_x = CENTRE_X + side * RAIL;
        let text_x = CENTRE_X + side * ELBOW;
        let edge_x = text_x - side * 6.0;
        Label {
            leader: format!(
                "{start_x:.1},{start_y:.1} {bend_x:.1},{bend_y:.1} \
                 {rail_x:.1},{bend_y:.1} {edge_x:.1},{row:.1}"
            ),
            x: format!("{text_x:.1}"),
            y: format!("{:.1}", row + 3.0),
            anchor: if self.right { "start" } else { "end" },
            name: self.name,
            count: self.count,
        }
    }
}

/// The nest ring from `start`: the operators of `tally` by node software.
fn node_ring(tally: &NodeTally, start: f64) -> Vec<RingSlice> {
    let slices = node_slices(&tally.nodes, tally.operators);
    let mut ring = Vec::with_capacity(slices.len());
    let mut angle = start;
    for slice_ in slices {
        let end = angle + slice_.count as f64 / tally.operators as f64 * 2.0 * PI;
        ring.push(RingSlice {
            path: ring_arc(CENTRE_X, CENTRE_Y, angle, end, NEST_OUTER, NEST_INNER),
            color: slice_.color,
            name: slice_.label,
            text: slice_.tooltip,
        });
        angle = end;
    }
    ring
}

/// The path of one annulus sector -- the slice shape both rings draw
/// with: out to `outer` at `start`, around to `end`, in to `inner`,
/// and back along the inner arc. A span that covers the whole ring
/// becomes two semicircles out and two back, so the hole survives and
/// the antipode stays at `start + PI` (both rings start at 12 o'clock,
/// so a hardcoded left point would sit 90 degrees off).
fn ring_arc(cx: f64, cy: f64, start: f64, end: f64, outer: f64, inner: f64) -> String {
    //* Close the whole ring as two semicircles out and back when one slice fills it.
    let span = end - start;
    if span >= 0.9999 * 2.0 * PI {
        let (ox, oy) = point_at(cx, cy, start, outer);
        let (ix, iy) = point_at(cx, cy, start, inner);
        let (mx, my) = point_at(cx, cy, start + PI, outer);
        let (imx, imy) = point_at(cx, cy, start + PI, inner);
        return format!(
            "M {ox:.2} {oy:.2} \
             A {outer} {outer} 0 1 1 {mx:.2} {my:.2} \
             A {outer} {outer} 0 1 1 {ox:.2} {oy:.2} Z \
             M {ix:.2} {iy:.2} \
             A {inner} {inner} 0 1 0 {imx:.2} {imy:.2} \
             A {inner} {inner} 0 1 0 {ix:.2} {iy:.2} Z"
        );
    }
    //* Otherwise draw one sector: out, around, in, and back along the inner arc.
    let large = if span > PI { 1 } else { 0 };
    let (ox, oy) = point_at(cx, cy, start, outer);
    let (ex, ey) = point_at(cx, cy, end, outer);
    let (eix, eiy) = point_at(cx, cy, end, inner);
    let (ix, iy) = point_at(cx, cy, start, inner);
    format!(
        "M {ox:.2} {oy:.2} \
         A {outer} {outer} 0 {large} 1 {ex:.2} {ey:.2} \
         L {eix:.2} {eiy:.2} \
         A {inner} {inner} 0 {large} 0 {ix:.2} {iy:.2} Z"
    )
}

/// The point at `angle` on the circle of `radius` around (cx, cy).
fn point_at(cx: f64, cy: f64, angle: f64, radius: f64) -> (f64, f64) {
    (cx + radius * angle.cos(), cy + radius * angle.sin())
}

/// The label rows for one column: `wants` (already sorted ascending) are
/// the rows the arcs prefer. Each row floors under the one above at the gap;
/// a column whose last row would leave the canvas lifts (shifts up) or, when
/// it cannot fit even lifted, compresses back inside.
fn place_rows(wants: &[f64]) -> Vec<f64> {
    //* Floor each row under the one above at the gap.
    let mut rows: Vec<f64> = Vec::with_capacity(wants.len());
    for want in wants {
        let floor = rows
            .last()
            .map_or(LABEL_MIN_Y, |previous| previous + LABEL_GAP);
        rows.push(want.max(floor));
    }
    //* Lift or compress the whole column when its last row would leave the canvas.
    let (Some(&first_row), Some(&last_row)) = (rows.first(), rows.last()) else {
        return rows;
    };
    let overflow = last_row - LABEL_MAX_Y;
    if overflow > 0.0 {
        let span = last_row - first_row;
        let budget = LABEL_MAX_Y - LABEL_MIN_Y;
        for row in &mut rows {
            *row = if span > budget {
                LABEL_MIN_Y + (*row - first_row) / span * budget
            } else {
                *row - overflow
            };
        }
    }
    rows
}

/// The larger of the two columns' row counts at ring start `candidate`:
/// every slice mid right of the axis counts right.
fn column_rows(candidate: f64, mid_offsets: &[f64]) -> usize {
    let right = mid_offsets
        .iter()
        .filter(|offset| (candidate + **offset).cos() >= 0.0)
        .count();
    right.max(mid_offsets.len() - right)
}

/// How far `candidate` sits from `ramp` around the circle, in [0, PI].
fn angular_distance(candidate: f64, ramp: f64) -> f64 {
    ((candidate - ramp + PI).rem_euclid(2.0 * PI) - PI).abs()
}

/// The ring's start angle: ramps from 12 o'clock toward the flipped
/// shape as labels arrive, then -- only when the ramp's start would
/// crowd a column past the measured capacity -- nudges to the nearest
/// start that fits, scored by row count then by distance from the ramp.
fn ring_start(drawn_labels: usize, operator_span: f64, mid_offsets: &[f64]) -> f64 {
    //* Ramp the start from 12 o'clock to the flipped shape as labels arrive.
    let progress =
        ((drawn_labels as f64 - ROTATE_FROM) / (ROTATE_TO - ROTATE_FROM)).clamp(0.0, 1.0);
    let ramp = (1.5 * PI - progress * operator_span / 2.0).rem_euclid(2.0 * PI);
    //* Keep the ramp when its columns fit; otherwise bisect the axis crossings for the nearest fit.
    if column_rows(ramp, mid_offsets) <= MAX_COL_ROWS {
        return ramp;
    }
    let mut crossings: Vec<f64> = mid_offsets
        .iter()
        .flat_map(|offset| {
            [
                (0.5 * PI - offset).rem_euclid(2.0 * PI),
                (1.5 * PI - offset).rem_euclid(2.0 * PI),
            ]
        })
        .collect();
    crossings.sort_by(|left, right| left.total_cmp(right));
    crossings.dedup();
    let mut candidates = Vec::with_capacity(crossings.len() + 1);
    candidates.push(ramp);
    for index in 0..crossings.len() {
        let first = crossings[index];
        let second = crossings[(index + 1) % crossings.len()];
        let span = (second - first).rem_euclid(2.0 * PI);
        candidates.push((first + span / 2.0).rem_euclid(2.0 * PI));
    }
    candidates
        .into_iter()
        .min_by(|left, right| {
            column_rows(*left, mid_offsets)
                .cmp(&column_rows(*right, mid_offsets))
                .then_with(|| {
                    angular_distance(*left, ramp)
                        .partial_cmp(&angular_distance(*right, ramp))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        })
        .unwrap_or(ramp)
}

/// The native tooltip for an outer-ring slice: the bucket's own
/// breakdown when it carries one, else the slice's line plus -- for an
/// operator slice -- the node software its coinbase tag claimed, and
/// for the synthetic slices a line saying where the count comes from.
fn outer_tip(slice: &ChartSlice, pct: f64) -> String {
    if let Some(tooltip) = &slice.tooltip {
        return tooltip.clone();
    }
    let mut tip = format!("{}: {} ({pct:.1}%)", slice.label, blocks(slice.count));
    if let Some(node) = &slice.node {
        tip.push('\n');
        tip.push_str(node);
    }
    //* The kind, never the label: a tag may claim either synthetic name.
    match slice.kind {
        SliceKind::Rest => tip.push_str("\nblocks this sharechain did not find"),
        SliceKind::Tagless => {
            tip.push_str("\ntheir coinbase names no operator, or is no longer stored");
        }
        SliceKind::Claimed | SliceKind::Bucket => {}
    }
    tip
}

/// The count and share that ride a label's last line, dash and all.
fn label_detail(count: usize, pct: f64) -> String {
    format!(" - {count} \u{b7} {pct:.1}%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::distribution::{NetworkBlocks, block_distribution};

    /// One of four blocks is the pool's: a quarter ring from twelve to three
    /// o'clock, labelled on the right, and the others' three quarters
    /// labelled on the left.
    #[test]
    fn a_donut_lays_out_its_rings_and_labels() {
        let donut = Donut::new(&block_distribution(
            [(Some("P2Poolv2 | Alpha | BCHN 29.2.1"), 1)],
            NetworkBlocks::Counted(4),
        ));
        let (alpha, alpha_label) = &donut.blocks[0];
        assert_eq!(
            alpha.path,
            "M 360.00 18.00 A 102 102 0 0 1 462.00 120.00 L 428.00 120.00 A 68 68 0 0 0 360.00 52.00 Z"
        );
        assert_eq!(alpha.text, "Alpha: 1 block (25.0%)\nBCHN 29.2.1");
        assert_eq!(
            *alpha_label,
            Label {
                leader: "434.2,45.8 437.1,42.9 472.0,42.9 483.0,42.9".to_string(),
                x: "489.0".to_string(),
                y: "45.9".to_string(),
                anchor: "start",
                name: "Alpha".to_string(),
                count: " - 1 \u{b7} 25.0%".to_string(),
            }
        );
        let (_, rest_label) = &donut.blocks[1];
        assert_eq!(rest_label.name, "Rest of network");
        assert_eq!(rest_label.anchor, "end");
        assert_eq!(rest_label.x, "231.0");
        assert_eq!(donut.nodes.len(), 1);
        assert_eq!(
            donut.nodes[0].text,
            "BCHN: 1 operator (100.0%), 1 block\n1 version\nBCHN 29.2.1: 1 operator, 1 block"
        );
    }

    #[test]
    fn a_list_of_the_slices_says_what_each_ring_shows() {
        let nested = Donut::new(&block_distribution(
            [(Some("P2Poolv2 | Alpha | BCHN 29.2.1"), 1)],
            NetworkBlocks::Counted(4),
        ));
        let plain = Donut::new(&block_distribution([], NetworkBlocks::Counted(4)));

        let nested: Vec<(&str, usize)> = nested
            .rings()
            .map(|(title, slices)| (title, slices.len()))
            .collect();
        let plain: Vec<(&str, usize)> = plain
            .rings()
            .map(|(title, slices)| (title, slices.len()))
            .collect();

        assert_eq!(
            nested,
            [("Blocks by operator", 2), ("Operators by node software", 1)]
        );
        assert_eq!(plain, [("Blocks by operator", 1)]);
    }

    /// A month of chipnet: both finders sit so close to twelve o'clock that
    /// their labels move down past each other's lines.
    #[test]
    fn the_lines_of_crowded_labels_do_not_cross() {
        let finds = [
            (Some("P2Poolv2 | Alpha | Knuth 1.11.0"), 2_030),
            (Some("P2Poolv2 | Beta | Knuth 1.11.0"), 1_725),
        ];
        let donut = Donut::new(&block_distribution(finds, NetworkBlocks::Counted(43_216)));
        let (_, alpha) = &donut.blocks[0];
        let (_, beta) = &donut.blocks[1];
        assert_eq!(alpha.leader, "375.4,16.1 376.0,12.2 472.0,12.2 483.0,20.0");
        assert_eq!(beta.leader, "402.9,24.1 404.5,20.5 472.0,20.5 483.0,46.0");
    }

    #[test]
    fn the_hole_counts_the_blocks_and_the_operators() {
        let hole = Hole::new(4, 1);
        assert_eq!(hole.total, TextLine::new(108.0, "4".to_string()));
        assert_eq!(hole.unit, TextLine::new(122.0, "blocks".to_string()));
        assert_eq!(
            hole.operators,
            Some((
                TextLine::new(138.0, "1".to_string()),
                TextLine::new(149.0, "operator".to_string())
            ))
        );
    }

    #[test]
    fn without_finds_there_is_no_nest_ring_and_the_hole_counts_blocks_alone() {
        let donut = Donut::new(&block_distribution([], NetworkBlocks::Counted(1)));
        assert_eq!(donut.blocks.len(), 1);
        assert_eq!(donut.nodes, Vec::new());
        assert_eq!(donut.hole.unit, TextLine::new(134.0, "block".to_string()));
        assert_eq!(donut.hole.operators, None);
    }

    /// An hour without a block anywhere, one in four hundred on mainnet.
    #[test]
    fn a_window_without_blocks_draws_no_slice() {
        let donut = Donut::new(&block_distribution([], NetworkBlocks::Counted(0)));
        assert_eq!(donut.rings().count(), 0);
        assert_eq!(donut.hole.total.text, "0");
    }

    #[test]
    fn test_ring_arc_draws_a_quarter_sector() {
        assert_eq!(
            ring_arc(300.0, 120.0, 0.0, PI / 2.0, 102.0, 68.0),
            "M 402.00 120.00 A 102 102 0 0 1 300.00 222.00 L 300.00 188.00 A 68 68 0 0 0 368.00 120.00 Z"
        );
    }

    #[test]
    fn test_ring_arc_draws_the_whole_ring_with_the_hole_intact() {
        assert_eq!(
            ring_arc(300.0, 120.0, 0.0, 2.0 * PI, 102.0, 68.0),
            "M 402.00 120.00 A 102 102 0 1 1 198.00 120.00 A 102 102 0 1 1 402.00 120.00 Z M 368.00 120.00 A 68 68 0 1 0 232.00 120.00 A 68 68 0 1 0 368.00 120.00 Z"
        );
    }

    #[test]
    fn test_ring_arc_whole_nest_ring_uses_the_start_as_antipode() {
        assert_eq!(
            ring_arc(360.0, 120.0, 1.0, 1.0 + 2.0 * PI, 64.0, 46.0),
            "M 394.58 173.85 A 64 64 0 1 1 325.42 66.15 A 64 64 0 1 1 394.58 173.85 Z M 384.85 158.71 A 46 46 0 1 0 335.15 81.29 A 46 46 0 1 0 384.85 158.71 Z"
        );
    }

    #[test]
    fn test_place_rows_spreads_rows_at_the_gap() {
        let rows = place_rows(&[25.0, 30.0, 220.0]);
        assert_eq!(rows, vec![25.0, 51.0, 220.0]);
    }

    #[test]
    fn test_place_rows_lifts_a_column_that_overflows_the_bottom() {
        let rows = place_rows(&[30.0, 100.0, 236.0]);
        assert_eq!(rows, vec![22.0, 92.0, 228.0]);
    }

    #[test]
    fn test_place_rows_compresses_a_column_that_cannot_lift() {
        let rows = place_rows(&[20.0, 75.0, 130.0, 185.0, 240.0]);
        assert_eq!(rows, vec![20.0, 72.0, 124.0, 176.0, 228.0]);
    }

    #[test]
    fn test_ring_start_holds_12_oclock_for_few_labels() {
        let start = ring_start(5, PI, &[0.1, 0.5, 1.0, 2.0, 4.0]);
        assert!((start - 1.5 * PI).abs() < 1e-9);
    }

    #[test]
    fn test_ring_start_flips_the_band_by_the_label_budget() {
        let start = ring_start(16, 2.0 * PI * 0.9, &[0.0; 16]);
        assert!(
            (start - (1.5 * PI - 0.5 * (2.0 * PI * 0.9))).abs() < 1e-9
                || (start - (1.5 * PI - 0.5 * (2.0 * PI * 0.9)).rem_euclid(2.0 * PI)).abs() < 1e-9
        );
    }

    #[test]
    fn test_column_rows_counts_the_larger_side_of_the_axis() {
        // Offsets all near 0 sit at the ramp's 12 o'clock mid; at start
        // 0 they are all right of the axis (cos(0) = 1).
        assert_eq!(column_rows(0.0, &[0.0, 0.1, 0.2]), 3);
        // At start PI every mid flips to the left column.
        assert_eq!(column_rows(PI, &[0.0, 0.1, 0.2]), 3);
        // A split mid stays split: two right, one left at start 0.
        assert_eq!(column_rows(0.0, &[0.0, 0.1, PI]), 2);
    }

    #[test]
    fn test_outer_tip_names_the_slice_count_share_and_node() {
        let slice = ChartSlice {
            label: "CyberAshven".to_string(),
            count: 2,
            color: "#d9d147".to_string(),
            node: Some("BCHN 29.2.1".to_string()),
            tooltip: None,
            kind: SliceKind::Claimed,
        };
        assert_eq!(
            outer_tip(&slice, 100.0 * 2.0 / 6.0),
            "CyberAshven: 2 blocks (33.3%)\nBCHN 29.2.1"
        );
    }

    #[test]
    fn test_outer_tip_says_the_rest_was_not_found_here() {
        let slice = ChartSlice {
            label: "Rest of network".to_string(),
            count: 5,
            color: "#8b5cf6".to_string(),
            node: None,
            tooltip: None,
            kind: SliceKind::Rest,
        };
        assert_eq!(
            outer_tip(&slice, 50.0),
            "Rest of network: 5 blocks (50.0%)\nblocks this sharechain did not find"
        );
    }

    #[test]
    fn test_outer_tip_says_the_unknown_finds_name_no_operator() {
        let slice = ChartSlice {
            label: "Unknown".to_string(),
            count: 1,
            color: "#565b60".to_string(),
            node: None,
            tooltip: None,
            kind: SliceKind::Tagless,
        };
        assert_eq!(
            outer_tip(&slice, 10.0),
            "Unknown: 1 block (10.0%)\n\
             their coinbase names no operator, or is no longer stored"
        );
    }

    #[test]
    fn test_outer_tip_prefers_the_buckets_own_breakdown() {
        let slice = ChartSlice {
            label: "More Operators".to_string(),
            count: 3,
            color: "#4973df".to_string(),
            node: None,
            tooltip: Some("2 smallest operators\nOp30: 2 (2.0%)\nOp31: 1 (1.0%)".to_string()),
            kind: SliceKind::Bucket,
        };
        assert_eq!(
            outer_tip(&slice, 3.0),
            "2 smallest operators\nOp30: 2 (2.0%)\nOp31: 1 (1.0%)"
        );
    }

    #[test]
    fn test_label_detail_carries_count_and_share_with_a_dash() {
        assert_eq!(label_detail(2, 100.0 * 2.0 / 6.0), " - 2 \u{b7} 33.3%");
    }
}
