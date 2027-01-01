// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! The Blocks chart tab: who found the blocks of a stretch of time, as a
//! donut drawn on the server. `p2poolv2_chart` counts the blocks and lays the
//! figure out, for the WASM dashboard too; this module writes it down.
//!
//! Beside a wide figure the slices carry labels and tooltips. What they say
//! also stands in a list, which takes their place where the figure is too
//! narrow for labels and which screen readers get everywhere.

use maud::{Html, html};
use p2poolv2_chart::{CENTRE_X, Distribution, Donut, HEIGHT, NEST_NOTE, RingSlice, WIDTH};

/// The donut of `distribution` with its list and note. `when` is the stretch
/// of time in words, "in the last day", and `is_in_sync` whether the node has
/// all it counts.
pub(crate) fn blocks_chart(distribution: &Distribution, when: &str, is_in_sync: bool) -> Html {
    let donut = Donut::new(distribution);
    html! {
        div.chart-wrap.donut-row {
            (figure(&donut, &format!("Blocks {when}")))
            div.donut-list {
                @for (title, slices) in donut.rings() {
                    h3 { (title) }
                    ul { @for slice in slices { (list_row(slice)) } }
                }
            }
        }
        p.donut-note {
            span {
                (distribution.note(when))
                @if !is_in_sync { " \u{b7} may be incomplete, see the node's status above" }
                @if !donut.nodes.is_empty() {
                    " \u{b7} " (NEST_NOTE)
                    @for slice in &donut.nodes { " " span.nest-name { (key(slice)) (slice.name) } }
                }
            }
        }
    }
}

/// A slice's row in the list: its colour and what its tooltip says.
fn list_row(slice: &RingSlice) -> Html {
    html! {
        li {
            (key(slice))
            span { (slice.text) }
        }
    }
}

/// A slice's colour, to stand beside its name.
fn key(slice: &RingSlice) -> Html {
    html! {
        svg.donut-key viewBox="0 0 1 1" aria-hidden="true" {
            rect width="1" height="1" fill=(slice.color) {}
        }
    }
}

/// Both rings, the labels beside them and the text in the hole.
fn figure(donut: &Donut, title: &str) -> Html {
    let hole = &donut.hole;
    html! {
        figure.chart.donut-nest[hole.operators.is_some()] {
            svg viewBox=(format!("0 0 {WIDTH} {HEIGHT}")) role="img" aria-label=(title) {
                @for (slice, label) in &donut.blocks {
                    g.slice-group {
                        (arc(slice))
                        polyline.donut-leader points=(label.leader) {}
                        text.donut-label x=(label.x) y=(label.y) text-anchor=(label.anchor) {
                            (label.name) tspan.donut-count { (label.count) }
                        }
                    }
                }
                @for slice in &donut.nodes {
                    g.slice-group { (arc(slice)) }
                }
                text.donut-total x=(CENTRE_X) y=(hole.total.y) text-anchor="middle" { (hole.total.text) }
                text.donut-unit x=(CENTRE_X) y=(hole.unit.y) text-anchor="middle" { (hole.unit.text) }
                @if let Some((count, unit)) = &hole.operators {
                    text.donut-nest-total x=(CENTRE_X) y=(count.y) text-anchor="middle" { (count.text) }
                    text.donut-nest-unit x=(CENTRE_X) y=(unit.y) text-anchor="middle" { (unit.text) }
                }
            }
        }
    }
}

/// A slice's shape with its tooltip.
fn arc(slice: &RingSlice) -> Html {
    html! {
        path.slice d=(slice.path) fill=(slice.color) { title { (slice.text) } }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2poolv2_chart::{NetworkBlocks, block_distribution};

    /// Its slices have no labels, and a tooltip only shows under a pointer.
    #[test]
    fn the_note_names_the_colours_of_the_inner_ring() {
        let distribution = block_distribution(
            [
                (Some("P2Poolv2 | Ann | BCHN 29.0.0"), 2),
                (Some("P2Poolv2 | Bob | Knuth"), 1),
            ],
            NetworkBlocks::Counted(6),
        );
        let markup = blocks_chart(&distribution, "in the last day", true).into_string();
        let (_, note) = markup.split_once("<p class=\"donut-note\">").unwrap();
        assert!(note.contains("</svg>BCHN</span>"));
        assert!(note.contains("</svg>Knuth</span>"));
    }
}
