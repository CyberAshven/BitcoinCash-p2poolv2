// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The Blocks chart tab's donut, drawn as SVG by Leptos. `p2poolv2_chart`
//! counts the blocks and lays the figure out, for the node's own pages too;
//! this module writes the layout down.

use leptos::prelude::*;
use p2poolv2_chart::{CENTRE_X, Distribution, Donut, HEIGHT, Label, NEST_NOTE, RingSlice, WIDTH};

/// The Blocks tab's figure: the window's distribution as a donut in
/// the card's row, with the note under it. `period` is the window's own
/// word ("hour", "day", ...). No data yet is the collecting note.
pub fn distribution_figure(distribution: Option<&Distribution>, period: &str) -> AnyView {
    //* Say so inside the same row and figure the donut uses, so the card keeps its height.
    let Some(distribution) = distribution else {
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
    let when = format!("in the last {period}");
    let donut = Donut::new(distribution);
    let lists = donut
        .rings()
        .map(|(title, slices)| {
            let rows = slices.into_iter().map(list_row).collect_view();
            view! {
                <h3>{title}</h3>
                <ul>{rows}</ul>
            }
        })
        .collect_view();
    let nest_note = (!donut.nodes.is_empty()).then(|| format!(" \u{b7} {NEST_NOTE}"));
    view! {
        <div class="chart-wrap donut-row">
            {figure(&donut, &format!("Blocks {when}"))}
            <div class="donut-list">{lists}</div>
        </div>
        <p class="donut-note">{distribution.note(&when)} {nest_note}</p>
    }
    .into_any()
}

/// Both rings, the labels beside them and the text in the hole.
fn figure(donut: &Donut, title: &str) -> impl IntoView + use<> {
    let labelled_slices = donut
        .blocks
        .iter()
        .map(|(slice, label)| {
            let Label {
                leader,
                x,
                y,
                anchor,
                name,
                count,
            } = label.clone();
            view! {
                <g class="slice-group">
                    {arc(slice)}
                    <polyline class="donut-leader" points=leader />
                    <text class="donut-label" x=x y=y text-anchor=anchor>
                        {name}
                        <tspan class="donut-count">{count}</tspan>
                    </text>
                </g>
            }
        })
        .collect_view();
    let nest_slices = donut
        .nodes
        .iter()
        .map(|slice| view! { <g class="slice-group">{arc(slice)}</g> })
        .collect_view();
    let hole = donut.hole.clone();
    let has_nest = hole.operators.is_some();
    let centre = CENTRE_X.to_string();
    view! {
        <figure class="chart" class:donut-nest=has_nest>
            <svg viewBox=format!("0 0 {WIDTH} {HEIGHT}") role="img" aria-label=title.to_string()>
                {labelled_slices}
                {nest_slices}
                <text class="donut-total" x=centre.clone() y=hole.total.y text-anchor="middle">
                    {hole.total.text}
                </text>
                <text class="donut-unit" x=centre.clone() y=hole.unit.y text-anchor="middle">
                    {hole.unit.text}
                </text>
                {hole.operators.map(|(count, unit)| {
                    view! {
                        <text
                            class="donut-nest-total"
                            x=centre.clone()
                            y=count.y
                            text-anchor="middle"
                        >
                            {count.text}
                        </text>
                        <text class="donut-nest-unit" x=centre y=unit.y text-anchor="middle">
                            {unit.text}
                        </text>
                    }
                })}
            </svg>
        </figure>
    }
}

/// A slice's shape with its tooltip.
fn arc(slice: &RingSlice) -> impl IntoView + use<> {
    view! {
        <path class="slice" d=slice.path.clone() fill=slice.color.clone()>
            <title>{slice.text.clone()}</title>
        </path>
    }
}

/// A slice's row in the list: its colour and what its tooltip says.
fn list_row(slice: &RingSlice) -> impl IntoView + use<> {
    view! {
        <li>
            <svg class="donut-key" viewBox="0 0 1 1" aria-hidden="true">
                <rect width="1" height="1" fill=slice.color.clone() />
            </svg>
            <span>{slice.text.clone()}</span>
        </li>
    }
}
