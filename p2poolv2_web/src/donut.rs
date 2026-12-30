// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Blocks chart tab's donut, drawn as SVG by Leptos.
//!
//! It draws what the replica's `chart.donut` draws: one slice per
//! operator the window's finds' coinbase tags claim, a leader-line
//! label per slice carrying its name, count and share, the window's
//! block total in the hole, and -- when the window holds finds -- the
//! node software tally as a second ring nested inside the hole with a
//! four-line centre. `distribution_figure` wraps the figure with the
//! method note and the row the card sizes off. Geometry is pure and
//! unit tested; the component only wires the pieces into one figure.

use std::f64::consts::PI;

use leptos::prelude::*;

use crate::distribution::{
    ChartSlice, Distribution, NodeSlice, SliceKind, donut_slices, method_note, node_slices,
    node_tally,
};

/// Canvas the donut and its two label columns share.
const WIDTH: f64 = 720.0;
const HEIGHT: f64 = 240.0;
/// The ring's centre, on the canvas' middle with or without the nest
/// ring: both label columns then split the width evenly, and the row
/// gives the figure the same place on the card either way, so a window
/// with no find puts the plain donut exactly where the nested one was.
/// The replica's off-centre plain cx belongs to its /donutn
/// arrangement, where a node-donut miniature sits beside the figure;
/// this app draws no miniature, so nothing needs the wide right column.
const CX: f64 = 360.0;
const CY: f64 = 120.0;
const RING: f64 = 85.0;
const THICK: f64 = 34.0;
/// The operator band's outer and inner radii (mid +/- half the stroke).
const OUTER: f64 = RING + THICK / 2.0;
const INNER: f64 = RING - THICK / 2.0;
/// Leader-line radii, ordered start < bend < rail so every leg runs
/// outward: the line leaves the ring at OUTER + 3, joins a vertical
/// rail outside the stroke, turns horizontal at the label's row and
/// stops a hair short of the text at the elbow.
const START_RADIUS: f64 = OUTER + 3.0;
const LABEL_OUT: f64 = RING + 24.0;
const RAIL: f64 = RING + THICK / 2.0 + 10.0;
const ELBOW: f64 = RING + 44.0;
/// Label rows on one side keep at least this far apart and stay inside
/// the canvas; a wrapped name grows its row's reach by one line each.
const LABEL_GAP: f64 = 26.0;
const LABEL_LINE: f64 = 13.0;
const LABEL_MIN_Y: f64 = 20.0;
const LABEL_MAX_Y: f64 = 228.0;
/// Labelled rows between which the ring's turn ramps: below FROM the
/// start is still 12 o'clock, by TO the operator band straddles it.
const ROTATE_FROM: f64 = 8.0;
const ROTATE_TO: f64 = 16.0;
/// Rows the wider column may hold before the start's crowd-nudge kicks in.
const MAX_COL_ROWS: usize = 16;
/// Approximate rendered width of one character at the label's 9.5px sans.
const CHAR_PX: f64 = 5.25;
/// The nested node ring's band: four clear of the operator band's inner
/// edge so the two rings read as two, leaving a 46-unit hole for the total.
const NEST_OUTER: f64 = 64.0;
const NEST_INNER: f64 = 46.0;

/// One label's geometry, decided before any group is emitted: the
/// arc's path and tooltip, the leader's two endpoints, the column the
/// name wraps to, and the row the spread finally gives it.
struct LabelSpec {
    start: (f64, f64),
    bend: (f64, f64),
    right: bool,
    want: f64,
    lines: Vec<String>,
    detail: String,
    arc: String,
    color: String,
    tip: String,
    y: f64,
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
             A {outer} {outer} 0 1 1 {ox:.2} {oy:.2} \
             L {ix:.2} {iy:.2} \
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

/// Break `label` into lines at its own " | " tag separators so no line
/// outgrows `width_px`; an unwrappable run stays one line (overflow
/// beats a mid-word break). `char_px` is the layout's estimate of one
/// character's width in viewBox units.
fn donut_wrap(label: &str, width_px: f64, char_px: f64) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for part in label.split(" | ") {
        let candidate = if current.is_empty() {
            part.to_string()
        } else {
            format!("{current} | {part}")
        };
        if !current.is_empty() && candidate.chars().count() as f64 * char_px > width_px {
            lines.push(std::mem::replace(&mut current, part.to_string()));
        } else {
            current = candidate;
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// The label rows for one column: `wants` (already sorted ascending)
/// are the rows the arcs prefer, `extents` how many lines each block
/// prints. Each row floors under the one above at the gap, counting
/// every wrapped line's reach; a column whose last block would leave
/// the canvas lifts (shifts up) or, when it cannot fit even lifted,
/// compresses back inside.
fn place_rows(wants: &[f64], extents: &[usize]) -> Vec<f64> {
    //* Floor each row under the one above at the gap, counting every wrapped line's reach.
    let mut rows = Vec::with_capacity(wants.len());
    for (want, extent) in wants.iter().zip(extents) {
        let reach = (*extent as f64 - 1.0) * LABEL_LINE;
        let floor = match rows.last() {
            Some(previous) => *previous + LABEL_GAP + reach,
            None => LABEL_MIN_Y + reach,
        };
        rows.push(want.max(floor));
    }
    //* Lift or compress the whole column when its last block would leave the canvas.
    let (Some(&last_row), Some(&first_extent), Some(&last_extent)) =
        (rows.last(), extents.first(), extents.last())
    else {
        return rows;
    };
    let last_height = (last_extent as f64 - 1.0) * LABEL_LINE;
    let first_floor = LABEL_MIN_Y + (first_extent as f64 - 1.0) * LABEL_LINE;
    let overflow = (last_row + last_height) - LABEL_MAX_Y;
    if overflow > 0.0 {
        let span = last_row - rows[0];
        let budget = LABEL_MAX_Y - last_height - first_floor;
        if span > budget && span > 0.0 {
            let top = rows[0];
            for row in rows.iter_mut() {
                *row = first_floor + (*row - top) / span * budget;
            }
        } else {
            for row in rows.iter_mut() {
                *row -= overflow;
            }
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
    let mut tip = format!("{}: {} blocks ({pct:.1}%)", slice.label, slice.count);
    if let Some(node) = &slice.node {
        tip.push('\n');
        tip.push_str(node);
    }
    //* The kind, never the label: a tag may claim either synthetic name.
    match slice.kind {
        SliceKind::Rest => tip.push_str("\nblocks this sharechain did not find"),
        SliceKind::Tagless => tip.push_str("\nfinds with no coinbase tag"),
        SliceKind::Claimed | SliceKind::Bucket => {}
    }
    tip
}

/// The count and share that ride a label's last line, dash and all.
fn label_detail(count: usize, pct: f64) -> String {
    format!(" - {count} \u{b7} {pct:.1}%")
}

/// The Blocks tab's donut: `slices` over `total` blocks, with the node
/// software ring nested in the hole when `nest` carries one. Returns
/// an empty view when there is no total, and the window's empty note
/// when every slice counts zero.
pub fn donut(
    title: &str,
    slices: &[ChartSlice],
    total: usize,
    nest: Option<(&[NodeSlice], usize)>,
) -> AnyView {
    //* Reject the empty window before any geometry, keeping the figure
    //* wrapper so the row keeps the chart's height.
    let counts: usize = slices.iter().map(|slice_| slice_.count).sum();
    if total == 0 || counts == 0 {
        return view! {
            <figure class="chart">
                <p class="empty">"No blocks to chart in this window."</p>
            </figure>
        }
        .into_any();
    }
    //* A total covering less than the drawn counts becomes the drawn sum, so shares stay honest.
    let total = total.max(counts);
    let (nest_slices, nest_total) = match nest {
        Some((slices_, operators)) if !slices_.is_empty() => (Some(slices_), operators),
        _ => (None, 0),
    };
    let nest_present = nest_slices.is_some();
    let cx = CX;
    //* Sweep every drawn slice and ramp the ring's start off any crowded column.
    let drawn: Vec<&ChartSlice> = slices.iter().filter(|slice_| slice_.count > 0).collect();
    let mut mid_offsets = Vec::with_capacity(drawn.len());
    let mut sweep_cursor = 0.0;
    for slice_ in &drawn {
        let sweep = slice_.count as f64 / total as f64 * 2.0 * PI;
        mid_offsets.push(sweep_cursor + sweep / 2.0);
        sweep_cursor += sweep;
    }
    let drawn_labels = drawn
        .iter()
        .filter(|slice_| slice_.kind != SliceKind::Rest)
        .count();
    let operator_span: f64 = drawn
        .iter()
        .filter(|slice_| slice_.kind != SliceKind::Rest)
        .map(|slice_| slice_.count as f64 / total as f64 * 2.0 * PI)
        .sum();
    let start = ring_start(drawn_labels, operator_span, &mid_offsets);
    //* Give each drawn slice its arc, tooltip and the column its wrapped name wants.
    let mut label_specs = Vec::with_capacity(drawn.len());
    let mut angle = start;
    for slice_ in drawn {
        let count = slice_.count;
        let fraction = count as f64 / total as f64;
        let end = angle + fraction * 2.0 * PI;
        let pct = fraction * 100.0;
        let mid = (angle + end) / 2.0;
        let right = mid.cos() >= 0.0;
        let column = if right {
            WIDTH - (cx + ELBOW) - 6.0
        } else {
            (cx - ELBOW) - 6.0
        };
        label_specs.push(LabelSpec {
            start: point_at(cx, CY, mid, START_RADIUS),
            bend: point_at(cx, CY, mid, LABEL_OUT),
            right,
            want: CY + LABEL_OUT * mid.sin(),
            lines: donut_wrap(&slice_.label, column, CHAR_PX),
            detail: label_detail(count, pct),
            arc: ring_arc(cx, CY, angle, end, OUTER, INNER),
            color: slice_.color.clone(),
            tip: outer_tip(slice_, pct),
            y: 0.0,
        });
        angle = end;
    }
    //* Spread each side's rows at the gap, lifting or compressing inside the canvas.
    for wants_right in [true, false] {
        let mut group: Vec<usize> = label_specs
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.right == wants_right)
            .map(|(index, _)| index)
            .collect();
        group.sort_by(|left, right| {
            label_specs[*left]
                .want
                .partial_cmp(&label_specs[*right].want)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if !group.is_empty() {
            let wants: Vec<f64> = group.iter().map(|index| label_specs[*index].want).collect();
            let extents: Vec<usize> = group
                .iter()
                .map(|index| label_specs[*index].lines.len())
                .collect();
            let rows = place_rows(&wants, &extents);
            for (index, row) in group.iter().zip(rows) {
                label_specs[*index].y = row;
            }
        }
    }
    //* Precompute the nest ring's arcs from the same start, then emit every group.
    let mut nest_arcs: Vec<(String, String, String)> = Vec::new();
    if let Some(slices_) = nest_slices {
        let nest_counts: usize = slices_.iter().map(|slice_| slice_.count).sum();
        let nest_sum = nest_total.max(nest_counts) as f64;
        let mut nest_angle = start;
        for slice_ in slices_.iter().filter(|slice_| slice_.count > 0) {
            let end = nest_angle + slice_.count as f64 / nest_sum * 2.0 * PI;
            nest_arcs.push((
                ring_arc(cx, CY, nest_angle, end, NEST_OUTER, NEST_INNER),
                slice_.color.clone(),
                slice_.tooltip.clone(),
            ));
            nest_angle = end;
        }
    }
    let nest_unit = if nest_total == 1 {
        "operator"
    } else {
        "operators"
    };
    let svg = view! {
        <svg viewBox=format!("0 0 {WIDTH} {HEIGHT}") role="img" aria-label=title>
            {label_specs.iter().map(|spec| {
                let (start_x, start_y) = spec.start;
                let (bend_x, bend_y) = spec.bend;
                let label_y = spec.y;
                let rail_x = cx + if spec.right { RAIL } else { -RAIL };
                let tx = cx + if spec.right { ELBOW } else { -ELBOW };
                let text_anchor = if spec.right { "start" } else { "end" };
                let edge_x = if spec.right { tx - 6.0 } else { tx + 6.0 };
                let points = format!(
                    "{start_x:.1},{start_y:.1} {bend_x:.1},{bend_y:.1} \
                     {rail_x:.1},{bend_y:.1} {rail_x:.1},{label_y:.1} \
                     {edge_x:.1},{label_y:.1}"
                );
                let arc = spec.arc.clone();
                let color = spec.color.clone();
                let tip = spec.tip.clone();
                let detail = spec.detail.clone();
                let lines = spec.lines.clone();
                view! {
                    <g class="slice-group">
                        <path class="slice" d=arc fill=color>
                            <title>{tip}</title>
                        </path>
                        <polyline class="donut-leader" points=points />
                        {lines.iter().enumerate().map(|(offset, line)| {
                            let line_y = label_y + 3.0
                                - (lines.len() as f64 - 1.0 - offset as f64) * LABEL_LINE;
                            let is_last = offset + 1 == lines.len();
                            let line = line.clone();
                            let detail = detail.clone();
                            view! {
                                <text
                                    class="donut-label"
                                    x=format!("{tx:.1}")
                                    y=format!("{line_y:.1}")
                                    text-anchor=text_anchor
                                >
                                    {line}
                                    {is_last.then(|| view! {
                                        <tspan class="donut-count">{detail}</tspan>
                                    })}
                                </text>
                            }
                        }).collect_view()}
                    </g>
                }
            }).collect_view()}
            {nest_arcs.iter().map(|(arc, color, tip)| {
                let arc = arc.clone();
                let color = color.clone();
                let tip = tip.clone();
                view! {
                    <g class="slice-group">
                        <path class="slice" d=arc fill=color>
                            <title>{tip}</title>
                        </path>
                    </g>
                }
            }).collect_view()}
            {nest_present.then(|| view! {
                <text
                    class="donut-total"
                    x=format!("{cx}")
                    y=format!("{}", CY - 12.0)
                    text-anchor="middle"
                >{total.to_string()}</text>
            })}
            {nest_present.then(|| view! {
                <text
                    class="donut-unit"
                    x=format!("{cx}")
                    y=format!("{}", CY + 2.0)
                    text-anchor="middle"
                >"blocks"</text>
            })}
            {nest_present.then(|| view! {
                <text
                    class="donut-nest-total"
                    x=format!("{cx}")
                    y=format!("{}", CY + 18.0)
                    text-anchor="middle"
                >{nest_total.to_string()}</text>
            })}
            {nest_present.then(|| view! {
                <text
                    class="donut-nest-unit"
                    x=format!("{cx}")
                    y=format!("{}", CY + 29.0)
                    text-anchor="middle"
                >{nest_unit}</text>
            })}
            {(!nest_present).then(|| view! {
                <text
                    class="donut-total"
                    x=format!("{cx}")
                    y=format!("{}", CY - 4.0)
                    text-anchor="middle"
                >{total.to_string()}</text>
            })}
            {(!nest_present).then(|| view! {
                <text
                    class="donut-unit"
                    x=format!("{cx}")
                    y=format!("{}", CY + 14.0)
                    text-anchor="middle"
                >"blocks"</text>
            })}
        </svg>
    };
    //* Wrap the svg in the figure class the nest (or its absence) claims.
    if nest_present {
        view! { <figure class="chart donut-nest">{svg}</figure> }.into_any()
    } else {
        view! { <figure class="chart">{svg}</figure> }.into_any()
    }
}

/// The Blocks tab's figure: the window's distribution as a donut in
/// the card's row, with the method note under it. `period` is the
/// window's own word ("hour", "day", ...). No data yet is the
/// collecting note; a window with no blocks at all is the donut's own
/// empty state inside the same row.
pub fn distribution_figure(distribution: Option<&Distribution>, period: &str) -> AnyView {
    //* Name the empty window before any geometry, inside the same figure
    //* and row the donut uses so the card height does not change.
    let Some(data) = distribution else {
        return view! {
            <div class="chart-wrap donut-row">
                <figure class="chart">
                    <p class="empty">
                        "Collecting data: the first blocks appear a minute or two after the node starts."
                    </p>
                </figure>
            </div>
            <p class="donut-note"></p>
        }
        .into_any();
    };
    //* Count the window into chart slices, the node tally and the method note.
    let slices = donut_slices(&data.slices, data.total);
    let tally = node_tally(&data.slices);
    let note = method_note(
        data.total,
        data.found,
        data.rest,
        period,
        data.block_interval,
    );
    //* Nest the node ring only when the window has finds to put in it.
    let nest = node_slices(&tally.nodes, tally.operators);
    let nest_arg = if nest.is_empty() {
        None
    } else {
        Some((nest.as_slice(), tally.operators))
    };
    let figure = donut(
        &format!("Blocks in the last {period}"),
        &slices,
        data.total,
        nest_arg,
    );
    view! {
        <div class="chart-wrap donut-row">{figure}</div>
        <p class="donut-note">{note}</p>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "M 402.00 120.00 A 102 102 0 1 1 198.00 120.00 A 102 102 0 1 1 402.00 120.00 L 368.00 120.00 A 68 68 0 1 0 232.00 120.00 A 68 68 0 1 0 368.00 120.00 Z"
        );
    }

    #[test]
    fn test_ring_arc_whole_nest_ring_uses_the_start_as_antipode() {
        assert_eq!(
            ring_arc(360.0, 120.0, 1.0, 1.0 + 2.0 * PI, 64.0, 46.0),
            "M 394.58 173.85 A 64 64 0 1 1 325.42 66.15 A 64 64 0 1 1 394.58 173.85 L 384.85 158.71 A 46 46 0 1 0 335.15 81.29 A 46 46 0 1 0 384.85 158.71 Z"
        );
    }

    #[test]
    fn test_donut_wrap_breaks_at_every_tag_separator_when_the_column_is_narrow() {
        assert_eq!(
            donut_wrap("P2Poolv2 | CyberAshven | BCHN 29.2.1", 60.0, CHAR_PX),
            vec![
                "P2Poolv2".to_string(),
                "CyberAshven".to_string(),
                "BCHN 29.2.1".to_string()
            ]
        );
    }

    #[test]
    fn test_donut_wrap_keeps_a_short_name_on_one_line() {
        assert_eq!(
            donut_wrap("SoloMiner", 60.0, CHAR_PX),
            vec!["SoloMiner".to_string()]
        );
    }

    #[test]
    fn test_donut_wrap_joins_parts_until_the_column_fills() {
        assert_eq!(
            donut_wrap("P2Poolv2 | CyberAshven | BCHN 29.2.1", 120.0, CHAR_PX),
            vec![
                "P2Poolv2 | CyberAshven".to_string(),
                "BCHN 29.2.1".to_string()
            ]
        );
    }

    #[test]
    fn test_place_rows_spreads_rows_at_the_gap() {
        let rows = place_rows(&[25.0, 30.0, 220.0], &[1, 1, 1]);
        assert_eq!(rows, vec![25.0, 51.0, 220.0]);
    }

    #[test]
    fn test_place_rows_floors_a_wrapped_block_below_the_row_above() {
        let rows = place_rows(&[22.0, 24.0, 30.0, 200.0], &[3, 2, 1, 1]);
        assert_eq!(rows, vec![46.0, 85.0, 111.0, 200.0]);
    }

    #[test]
    fn test_place_rows_lifts_a_column_that_overflows_the_bottom() {
        let rows = place_rows(&[30.0, 100.0, 236.0], &[1, 1, 1]);
        assert_eq!(rows, vec![22.0, 92.0, 228.0]);
    }

    #[test]
    fn test_place_rows_compresses_a_column_that_cannot_lift() {
        let rows = place_rows(&[20.0, 75.0, 130.0, 185.0, 240.0], &[1, 1, 1, 1, 1]);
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
    fn test_outer_tip_says_the_unknown_finds_had_no_tag() {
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
            "Unknown: 1 blocks (10.0%)\nfinds with no coinbase tag"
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
