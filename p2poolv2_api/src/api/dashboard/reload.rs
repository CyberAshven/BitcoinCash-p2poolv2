// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! How a page of the dashboard loads, and loads again by itself. No page runs
//! a script, so the page's head tells the browser.

use axum::http::{HeaderMap, Uri, header};
use std::fmt;

/// Seconds between the reloads of a page that shows what is new: about the
/// time between two shares, so most reloads bring one.
pub(crate) const RELOAD_SECONDS: u32 = 10;

/// How a page loads: what its head tells the browser, and the button that
/// turns its reload off and on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Loading {
    /// When the page loads again by itself; a page that stays has none.
    pub(crate) reload: Option<Reload>,
    /// Where the menu bar's Auto button leads: to this page with its reload
    /// turned off, or on again. Most pages have no such button.
    pub(crate) switch: Option<String>,
    /// Whether the browser waits for the whole page before it paints it.
    pub(crate) whole: bool,
}

impl Loading {
    /// For the page that `uri` and `headers` asked for, if it shows what is
    /// new: it loads again every [`RELOAD_SECONDS`] while `is_on`.
    pub(crate) fn renewing(is_on: bool, uri: &Uri, headers: &HeaderMap) -> Self {
        let reload = is_on.then(|| Reload::in_place(RELOAD_SECONDS, uri, headers));
        Self {
            switch: Some(switched(uri, !is_on)),
            ..Self::at_a_place(reload, headers)
        }
    }

    /// For a page that does not start at its top: a link or a form leads to a
    /// part of it (`#chart`), or it loads again where the visitor has
    /// scrolled to.
    ///
    /// Chromium paints as much of a page as it has read, and goes to the
    /// place once the page is long enough. On a slow device that shows the
    /// top for up to a second, at every click and every reload. Told to wait
    /// for the whole page, it leaves the one before on the screen. WebKit
    /// understands that too, but goes to the place later for it, and Firefox
    /// does not know it, so only Chromium is told.
    pub(crate) fn at_a_place(reload: Option<Reload>, headers: &HeaderMap) -> Self {
        Self {
            reload,
            switch: None,
            whole: is_browser(headers, "Chrome/"),
        }
    }
}

/// The address `uri` with its page's reload turned on or off. It is on
/// unless the address says `auto=off`.
fn switched(uri: &Uri, is_on: bool) -> String {
    let query = uri.query().unwrap_or_default();
    let parts: Vec<&str> = query
        .split('&')
        .filter(|part| !part.is_empty() && !part.starts_with("auto="))
        .chain((!is_on).then_some("auto=off"))
        .collect();
    if parts.is_empty() {
        uri.path().to_string()
    } else {
        format!("{}?{}", uri.path(), parts.join("&"))
    }
}

/// Whether the browser that sent `headers` calls itself `name`. On an iPhone
/// all of them are Safari's engine, and say `CriOS/` or `FxiOS/` instead.
fn is_browser(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|agent| agent.to_str().ok())
        .is_some_and(|agent| agent.contains(name))
}

/// What the `http-equiv="refresh"` of a page says. Printed, it is the value
/// of its `content`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reload {
    seconds: u32,
    /// The address to load, when it has to be named.
    address: Option<String>,
}

impl Reload {
    /// Loads the page that `uri` and `headers` asked for after `seconds`, and
    /// leaves its visitor where they have scrolled to, also when a link
    /// brought them to one part of it (`#chart`). Every page has such a link:
    /// "Skip to the content".
    ///
    /// It takes two ways to say that. By the HTML standard, and in Chromium,
    /// an own address with a `#` is a place on the page that is already
    /// there, so nothing would load: the address has to be named without that
    /// part. Firefox takes such an address for another page and starts at its
    /// top, but loads its own as it is. Safari does either. The node cannot
    /// see whether an address has a `#`, so it goes by the browser alone.
    ///
    /// An address that starts with two slashes is not named: the browser
    /// would take it for another site.
    pub(crate) fn in_place(seconds: u32, uri: &Uri, headers: &HeaderMap) -> Self {
        let address = uri
            .path_and_query()
            .map(|address| address.as_str())
            .filter(|address| !address.starts_with("//") && !is_browser(headers, "Firefox/"))
            .map(str::to_string);
        Self { seconds, address }
    }

    /// How long the page stays, for the page to say so.
    pub(crate) fn seconds(&self) -> u32 {
        self.seconds
    }
}

impl fmt::Display for Reload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.seconds)?;
        match &self.address {
            Some(address) => write!(formatter, "; url={address}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// The button keeps what else the address asks for, and an address that
    /// asks for nothing stays as short as it was.
    #[test]
    fn the_switch_leads_to_the_same_page() {
        let shares = Uri::from_static("/dashboard/shares");
        let chart = Uri::from_static("/dashboard?auto=off&range=1w&chart=blocks");
        assert_eq!(switched(&shares, false), "/dashboard/shares?auto=off");
        assert_eq!(switched(&chart, true), "/dashboard?range=1w&chart=blocks");
        assert_eq!(
            switched(&chart, false),
            "/dashboard?range=1w&chart=blocks&auto=off"
        );
        let paused = Uri::from_static("/dashboard/shares?auto=off");
        assert_eq!(switched(&paused, true), "/dashboard/shares");
    }

    #[test]
    fn firefox_loads_its_own_address() {
        let uri = Uri::from_static("/dashboard?range=1h&chart=blocks");
        let mut headers = HeaderMap::with_capacity(1);
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (X11; Linux x86_64; rv:150.0) Gecko/20100101 Firefox/150.0",
            ),
        );
        assert_eq!(Reload::in_place(10, &uri, &headers).to_string(), "10");
    }

    /// Chrome, Safari, and what Firefox is on an iPhone: Safari's engine.
    #[test]
    fn other_browsers_are_told_the_address() {
        let uri = Uri::from_static("/dashboard?range=1h&chart=blocks");
        let named = "10; url=/dashboard?range=1h&chart=blocks";
        assert_eq!(
            Reload::in_place(10, &uri, &HeaderMap::new()).to_string(),
            named
        );
        let mut headers = HeaderMap::with_capacity(1);
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 \
                 (KHTML, like Gecko) FxiOS/150.0 Mobile/15E148 Safari/605.1.15",
            ),
        );
        assert_eq!(Reload::in_place(10, &uri, &headers).to_string(), named);
    }

    #[test]
    fn a_page_never_leads_to_another_site() {
        let uri = Uri::from_static("//example.com/dashboard");
        let reload = Reload::in_place(10, &uri, &HeaderMap::new());
        assert_eq!(reload.to_string(), "10");
    }

    /// nginx has a page of its own for while the node is away. It answers at
    /// every address, also at `//example.com/`, so it names the query alone.
    #[test]
    fn the_page_of_nginx_never_leads_to_another_site() {
        const TEMPLATE: &str = include_str!(
            "../../../../ansible/roles/nginx_p2poolv2/templates/p2poolv2_away.conf.j2"
        );
        assert!(TEMPLATE.contains(r#"add_header Refresh "5; url=?$args" always;"#));
    }

    #[test]
    fn chromium_waits_for_the_whole_page() {
        let mut headers = HeaderMap::with_capacity(1);
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                 Chrome/148.0.0.0 Safari/537.36",
            ),
        );
        assert!(Loading::at_a_place(None, &headers).whole);
    }

    /// Chrome on an iPhone is Safari's engine, which would come later to the
    /// place.
    #[test]
    fn safaris_engine_is_not_told_to_wait() {
        let mut headers = HeaderMap::with_capacity(1);
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_static(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 26_0 like Mac OS X) AppleWebKit/605.1.15 \
                 (KHTML, like Gecko) CriOS/148.0.0.0 Mobile/15E148 Safari/604.1",
            ),
        );
        assert!(!Loading::at_a_place(None, &headers).whole);
    }
}
