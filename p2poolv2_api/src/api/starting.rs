// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the API answers while the node is starting.
//!
//! A node opens its store and waits for its Bitcoin Cash node before it has
//! anything to serve, and a Bitcoin Cash node's first sync takes hours or
//! days. In that time every page's address shows how far the start is, and
//! reloads itself until the page is there; `/node_status` says the same as
//! JSON; `/health` and every other route answer 503. The login is asked for
//! where the running node asks for it.

use crate::api::auth::{ApiLogin, auth_middleware, is_operators_request};
use crate::api::dashboard::page_headers::add_page_headers;
use crate::api::dashboard::pages::Site;
use crate::api::dashboard::pages::node_status::starting;
use crate::api::dashboard::reload::Reload;
use crate::api::dashboard::{assets, starting_site};
use crate::api::node_status::{NodeStatus, NodeWatch};
use crate::api::server::{AppConfig, WebOptions, add_basic_challenge};
use axum::extract::{FromRef, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::map_response;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router, middleware};
use serde_json::json;
use std::sync::Arc;
use tower_http::cors::CorsLayer;

/// Seconds between two looks at a starting node, for its page and for a
/// client that honours `Retry-After`.
const LOOK_AGAIN_SECONDS: u32 = 5;

/// All that is known of a node that is starting.
pub(crate) struct StartingNode {
    pub(crate) login: ApiLogin,
    pub(crate) web: WebOptions,
    pub(crate) app_config: AppConfig,
    pub(crate) node_watch: NodeWatch,
}

impl StartingNode {
    fn status(&self, headers: &HeaderMap) -> NodeStatus {
        let for_operator = is_operators_request(&self.login, &self.web, headers);
        self.node_watch.status(&self.app_config, for_operator, None)
    }
}

/// The login of a starting node, for [`auth_middleware`].
impl FromRef<Arc<StartingNode>> for ApiLogin {
    fn from_ref(node: &Arc<StartingNode>) -> Self {
        node.login.clone()
    }
}

/// The routes of `node` until it is up.
pub(crate) fn router(node: StartingNode) -> Router {
    let is_public = node.web.public;
    let cors_allowed = node.app_config.cors_allowed;
    let node = Arc::new(node);
    let ask_for_login = |routes: Router<Arc<StartingNode>>| {
        routes
            .layer(middleware::from_fn_with_state(
                node.clone(),
                auth_middleware,
            ))
            .layer(middleware::from_fn(add_basic_challenge))
    };

    let open_routes = Router::new()
        .route("/", get(page))
        .route("/dashboard", get(page))
        .route("/dashboard/{*page}", any(page))
        .route("/dashboard/assets/{name}", get(assets::serve))
        .layer(map_response(add_page_headers))
        .route("/node_status", get(node_status))
        .fallback(not_yet)
        .method_not_allowed_fallback(not_yet);
    let signin = Router::new()
        .route("/signin", get(page))
        .layer(map_response(add_page_headers));
    let routes = if is_public {
        open_routes.merge(ask_for_login(signin))
    } else {
        ask_for_login(open_routes.merge(signin))
    };
    //* The running node reads the login of /ws from its address, so it is not
    //* asked for here.
    let mut routes = routes.merge(Router::new().route("/ws", get(not_yet)));
    if cors_allowed {
        routes = routes.layer(CorsLayer::permissive());
    }
    routes.with_state(node)
}

async fn page(State(node): State<Arc<StartingNode>>, uri: Uri, headers: HeaderMap) -> Response {
    let site = Site {
        auth: node.login.is_set(),
        ..starting_site(&node.app_config)
    };
    let look_again = Reload::in_place(LOOK_AGAIN_SECONDS, &uri, &headers);
    let page = starting(&site, &node.status(&headers), look_again);
    unavailable(Html(page.into_string()))
}

async fn node_status(
    State(node): State<Arc<StartingNode>>,
    headers: HeaderMap,
) -> Json<NodeStatus> {
    Json(node.status(&headers))
}

/// Any other route.
async fn not_yet() -> Response {
    unavailable(Json(json!({
        "error": "This node is starting; /node_status says how far it is"
    })))
}

/// `body` as a 503 that says when to ask again.
fn unavailable(body: impl IntoResponse) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, LOOK_AGAIN_SECONDS.to_string())],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests;
