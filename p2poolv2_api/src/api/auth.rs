// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use crate::api::error::ApiError;
use crate::api::server::{AppState, WebOptions};
use axum::{
    Extension,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::Response,
};
use base64::Engine;
use p2poolv2_lib::auth::password_to_hmac;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tracing::warn;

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
    if !web.public {
        return true;
    }
    let (Some(expected_user), Some(expected_token)) = (&state.auth_user, &state.auth_token) else {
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
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    // If no auth is configured, allow all requests
    let (Some(expected_user), Some(expected_token)) = (&state.auth_user, &state.auth_token) else {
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
