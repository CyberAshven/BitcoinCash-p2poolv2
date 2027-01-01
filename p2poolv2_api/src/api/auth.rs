// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::error::ApiError;
use crate::api::server::{AppState, WebOptions};
use axum::{
    Extension,
    extract::{FromRef, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::Response,
};
use base64::Engine;
use p2poolv2_lib::auth::password_to_hmac;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tracing::warn;

/// The login `[api]` sets, which the node's own routes ask for. It is one
/// only with both parts: with either missing the API has no login.
#[derive(Clone, Debug)]
pub(crate) struct ApiLogin {
    /// The user name and the `salt$hmac` token of the password.
    user_and_token: Option<(String, String)>,
}

impl ApiLogin {
    pub(crate) fn new(auth_user: Option<&str>, auth_token: Option<&str>) -> Self {
        Self {
            user_and_token: auth_user
                .zip(auth_token)
                .map(|(user, token)| (user.to_string(), token.to_string())),
        }
    }

    pub(crate) fn is_set(&self) -> bool {
        self.user_and_token.is_some()
    }
}

/// The login of a running node, for [`auth_middleware`].
impl FromRef<Arc<AppState>> for ApiLogin {
    fn from_ref(state: &Arc<AppState>) -> Self {
        ApiLogin::new(state.auth_user.as_deref(), state.auth_token.as_deref())
    }
}

/// Decode base64 credentials, parse `user:password`, and validate against
/// the expected username and stored token. Returns `Ok(())` on success or
/// `Err(UNAUTHORIZED)` on any validation failure.
pub(crate) fn validate_credentials(
    base64_credentials: &str,
    expected_user: &str,
    expected_token: &str,
) -> Result<(), StatusCode> {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(base64_credentials)
        .map_err(|_| {
            warn!("Failed to decode base64 credentials");
            StatusCode::UNAUTHORIZED
        })?;

    let decoded_str = String::from_utf8(decoded).map_err(|_| {
        warn!("Invalid UTF-8 in credentials");
        StatusCode::UNAUTHORIZED
    })?;

    let parts: Vec<&str> = decoded_str.splitn(2, ':').collect();
    if parts.len() != 2 {
        warn!("Invalid credentials format");
        return Err(StatusCode::UNAUTHORIZED);
    }

    let (username, password) = (parts[0], parts[1]);
    if username == expected_user && validate_password(password, expected_token) {
        Ok(())
    } else {
        warn!("Invalid username or password");
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// Validate password against stored salt$hmac token.
fn validate_password(password: &str, stored_token: &str) -> bool {
    // Parse stored token format: salt$hmac
    let parts: Vec<&str> = stored_token.split('$').collect();
    if parts.len() != 2 {
        warn!("Invalid auth_token format, expected salt$hmac");
        return false;
    }

    let salt = parts[0];
    let expected_hmac = parts[1];

    let computed_hmac = match password_to_hmac(salt, password) {
        Ok(hmac) => hmac,
        Err(error) => {
            warn!("Failed to compute HMAC: {error}");
            return false;
        }
    };

    computed_hmac
        .as_bytes()
        .ct_eq(expected_hmac.as_bytes())
        .into()
}

/// Whether a request comes from the node's operator, who sees what other
/// readers of a public node do not: the IP address and port of each
/// connected peer, in `/peers` and on the dashboard, and the form that sends
/// a transaction to the pool.
///
/// A node that is not public serves its pages behind [`auth_middleware`],
/// beside `/blocked_ips`: a request that reaches them carries the node's
/// login, or the node has none and treats every caller as its operator. A
/// public node serves them to anyone, so there only a request carrying the
/// configured login as Basic credentials is the operator's, and with no
/// login configured no request is. The caller's own address is not
/// consulted: behind a reverse proxy every visitor arrives from loopback.
pub(crate) fn is_operator(state: &AppState, web: &WebOptions, headers: &HeaderMap) -> bool {
    let login = ApiLogin::new(state.auth_user.as_deref(), state.auth_token.as_deref());
    is_operators_request(&login, web, headers)
}

/// [`is_operator`] for a node whose login is `login`, also while it is
/// still starting and has no [`AppState`].
pub(crate) fn is_operators_request(
    login: &ApiLogin,
    web: &WebOptions,
    headers: &HeaderMap,
) -> bool {
    if !web.public {
        return true;
    }
    let Some((expected_user, expected_token)) = &login.user_and_token else {
        return false;
    };
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
        .is_some_and(|credentials| {
            validate_credentials(credentials, expected_user, expected_token).is_ok()
        })
}

/// Authentication middleware that checks for valid Basic authentication
pub(crate) async fn auth_middleware(
    State(login): State<ApiLogin>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // If no auth is configured, allow all requests
    let Some((expected_user, expected_token)) = &login.user_and_token else {
        return Ok(next.run(request).await);
    };

    // Get Authorization header
    let auth_header = headers.get("Authorization").and_then(|h| h.to_str().ok());

    match auth_header {
        Some(header) if header.starts_with("Basic ") => {
            let credentials = &header[6..]; // Skip "Basic "
            validate_credentials(credentials, expected_user, expected_token)?;
            Ok(next.run(request).await)
        }
        Some(_) => {
            warn!("Invalid Authorization header format, expected Basic auth");
            Err(StatusCode::UNAUTHORIZED)
        }
        None => {
            warn!("Missing Authorization header");
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

/// Lets only the node's operator through ([`is_operator`]) to the node's own
/// routes, before the body of the request is read. It stands behind
/// [`auth_middleware`], which lets everyone through while no login is
/// configured: on a public node that is anyone on the internet.
pub(crate) async fn operator_middleware(
    State(state): State<Arc<AppState>>,
    Extension(web): Extension<WebOptions>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    if is_operator(&state, &web, &headers) {
        return Ok(next.run(request).await);
    }
    Err(ApiError::Forbidden(
        "This public node has no login, so nobody can show that it is theirs. To use this route, its operator sets auth_user and auth_token under [api] (p2poolv2_cli gen-auth), or turns public_dashboard off.".to_string(),
    ))
}

/// Tells a cache on the way, such as a reverse proxy's, that the answer to a
/// request with a login is for its sender alone (`Cache-Control: private`).
/// Not every cache assumes that by itself: one that does not would hand the
/// operator's pages, with the peers' addresses on them, to the next visitor.
/// An answer that says itself how long it may be kept, such as a stylesheet,
/// goes out as it is.
pub(crate) async fn keep_from_shared_caches(request: Request, next: Next) -> Response {
    let has_login = request.headers().contains_key(header::AUTHORIZATION);
    let mut response = next.run(request).await;
    if has_login {
        response
            .headers_mut()
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("private"));
    }
    response
}
