// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a browser may do with the dashboard's pages, said in headers.
//!
//! The pages run no script, so the browser is told to run none: should a
//! miner's name or a share's tag ever reach a page as markup, it can neither
//! run code, load anything from elsewhere, nor send a form to another site.

use axum::http::{HeaderName, HeaderValue, header};
use axum::response::Response;

/// Nothing but this node's own stylesheets, fonts and logos, and the small
/// pictures those stylesheets carry in themselves; forms go to this node
/// only; a frame may open a wallet, by the links of
/// [`super::out_of_band::connector`], but no page; and no other site may show
/// a page in a frame, where it could make the operator click what they do not
/// see.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'self'; \
     img-src 'self' data:; font-src 'self'; form-action 'self'; base-uri 'none'; \
     frame-src wc: wiz: bch-cc-v1:; frame-ancestors 'none'";

/// `same-origin` keeps the address of a page, which can hold a miner's
/// address, from the sites it links to. Not `no-referrer`: with that a
/// browser also hides from this node where a form was sent from, and the
/// check for forms other sites send ([`tower_http::csrf::CsrfLayer`]) would
/// refuse this node's own over plain HTTP.
const PAGE_HEADERS: [(HeaderName, HeaderValue); 4] = [
    (
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    ),
    (
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    ),
    (
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    ),
    (header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY")),
];

/// `response` with [`PAGE_HEADERS`], as a layer on the routes of the pages. The
/// stylesheets and pictures those routes serve too are left as they are: a
/// logo has its colours from a style of its own, which the policy would forbid
/// it wherever a browser applies a picture's own headers to it.
pub(crate) async fn add_page_headers(mut response: Response) -> Response {
    let content_type = response.headers().get(header::CONTENT_TYPE);
    if content_type.is_some_and(|value| value.as_bytes().starts_with(b"text/html")) {
        response.headers_mut().extend(PAGE_HEADERS);
    }
    response
}
