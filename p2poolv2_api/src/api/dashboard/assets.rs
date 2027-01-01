// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The dashboard's stylesheets, fonts and logos, built into the node binary.
//!
//! The design is CashDragon0's dashboard from PR #8: Pico CSS, his
//! stylesheet, the Ubuntu font and the Bitcoin Cash logo. `pages.css` adds
//! what the server-rendered pages need on top of it. The files are compiled
//! in with `include_bytes!`, so the node serves them from static memory and
//! reads nothing from disk. See `assets/README.md` for their sources and
//! licences.
//!
//! They are also the Rust/WASM dashboard's (`p2poolv2_web`) only styling:
//! trunk bundles the same files, and `style_guard` keeps it that way.

use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::hash::{DefaultHasher, Hasher};
use std::sync::LazyLock;

/// How long browsers may reuse an asset before asking again.
const CACHE_CONTROL: &str = "public, max-age=86400";

/// CashDragon0's stylesheet followed by the additions for these pages, served
/// as one file.
const DASHBOARD_CSS: &str = concat!(
    include_str!("assets/dashboard.css"),
    "\n",
    include_str!("assets/pages.css")
);

/// A file built into the binary.
struct Asset {
    name: &'static str,
    content_type: &'static str,
    body: &'static [u8],
    /// Tells this copy of the file from an older one a browser may hold. It
    /// is read off the bytes, so no change of a file goes unnoticed.
    version: String,
}

impl Asset {
    fn new(name: &'static str, content_type: &'static str, body: &'static [u8]) -> Self {
        let mut hasher = DefaultHasher::new();
        hasher.write(body);
        Self {
            name,
            content_type,
            body,
            version: format!("{:016x}", hasher.finish()),
        }
    }

    /// What a browser names its copy by when it asks about it. Weak (`W/`),
    /// because the same copy also travels compressed.
    fn tag(&self) -> String {
        format!("W/\"{}\"", self.version)
    }
}

const STYLESHEET: &str = "text/css; charset=utf-8";
const FONT: &str = "font/woff2";
const LOGO: &str = "image/svg+xml";

static ASSETS: LazyLock<[Asset; 6]> = LazyLock::new(|| {
    [
        Asset::new(
            "pico.min.css",
            STYLESHEET,
            include_bytes!("assets/pico.min.css"),
        ),
        Asset::new("dashboard.css", STYLESHEET, DASHBOARD_CSS.as_bytes()),
        Asset::new(
            "ubuntu-400.woff2",
            FONT,
            include_bytes!("assets/ubuntu-400.woff2"),
        ),
        Asset::new(
            "ubuntu-700.woff2",
            FONT,
            include_bytes!("assets/ubuntu-700.woff2"),
        ),
        Asset::new(
            "logo-horizontal-wt.svg",
            LOGO,
            include_bytes!("assets/logo-horizontal-wt.svg"),
        ),
        Asset::new(
            "logo-circle.svg",
            LOGO,
            include_bytes!("assets/logo-circle.svg"),
        ),
    ]
});

/// The asset called `name`, if there is one.
fn asset(name: &str) -> Option<&'static Asset> {
    ASSETS.iter().find(|asset| asset.name == name)
}

/// The URL a page links the asset `name` with. It changes with the file, so
/// browsers holding a cached copy fetch the new one.
pub(crate) fn href(name: &str) -> String {
    let address = format!("/dashboard/assets/{name}");
    match asset(name) {
        Some(asset) => format!("{address}?v={}", asset.version),
        None => address,
    }
}

/// Serve the asset in the path, or 404.
///
/// A browser that asks about the copy it holds hears when that is still the
/// right one. WebKit, Safari's engine, asks for the stylesheets and the logo
/// at every reload of a page. Sent whole each time, they are twice the data
/// of the page, and now and then WebKit's test build crashes as it reads them
/// again.
pub(crate) async fn serve(Path(name): Path<String>, headers: HeaderMap) -> Response {
    let Some(asset) = asset(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    //* What a cache goes by. The short answer carries all of it too.
    let caching = [
        (header::CACHE_CONTROL, CACHE_CONTROL.to_string()),
        (header::VARY, header::ACCEPT_ENCODING.to_string()),
        (header::ETAG, asset.tag()),
    ];
    if holds(&headers, &asset.version) {
        return (StatusCode::NOT_MODIFIED, caching).into_response();
    }
    let kind = [
        (header::CONTENT_TYPE, asset.content_type),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (caching, kind, asset.body).into_response()
}

/// Whether a browser says in `headers` that it holds the copy of this
/// `version`. It makes no difference whether its tag is weak: a proxy on the
/// way may have changed that.
fn holds(headers: &HeaderMap, version: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|tags| tags.to_str().ok())
        .flat_map(|tags| tags.split(','))
        .any(|tag| tag.trim().trim_start_matches("W/").trim_matches('"') == version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn every_linked_asset_exists() {
        for name in [
            "pico.min.css",
            "dashboard.css",
            "ubuntu-400.woff2",
            "ubuntu-700.woff2",
            "logo-horizontal-wt.svg",
            "logo-circle.svg",
        ] {
            let asset = asset(name).unwrap_or_else(|| panic!("{name} is missing"));
            assert!(!asset.body.is_empty(), "{name} is empty");
        }
        assert!(asset("dashboard.js").is_none());
        assert!(asset("../Cargo.toml").is_none());
    }

    #[test]
    fn the_stylesheet_carries_both_parts() {
        assert!(DASHBOARD_CSS.contains(".kpi-card"));
        assert!(DASHBOARD_CSS.contains(".header-search"));
    }

    #[test]
    fn a_changed_file_is_another_copy() {
        let before = Asset::new("pages.css", STYLESHEET, b".kpi-card { color: red }");
        let after = Asset::new("pages.css", STYLESHEET, b".kpi-card { color: tan }");
        assert_ne!(before.version, after.version);
        assert_ne!(before.tag(), after.tag());
    }

    #[test]
    fn a_page_links_the_copy_in_this_binary() {
        let stylesheet = asset("dashboard.css").unwrap();
        assert_eq!(
            href("dashboard.css"),
            format!("/dashboard/assets/dashboard.css?v={}", stylesheet.version)
        );
    }

    #[test]
    fn a_browser_may_name_more_than_one_copy() {
        let mut headers = HeaderMap::with_capacity(1);
        assert!(!holds(&headers, "new"));
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"old\", W/\"new\""),
        );
        assert!(holds(&headers, "old"));
        assert!(holds(&headers, "new"));
        assert!(!holds(&headers, "newer"));
    }
}
