// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::error::Error;
use std::fmt;
use tracing::error;

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    /// Only the node's operator may ask that.
    Forbidden(String),
    NotFound(String),
    ServerError(String),
    /// The node cannot answer yet, e.g. its PPLNS window is still loading or
    /// the API is at its concurrent store read limit; the client should
    /// retry. Answered as 503 with a Retry-After header.
    ServiceUnavailable(String),
}

/// Seconds a client is told to wait before retrying a 503.
pub(crate) const RETRY_AFTER_SECONDS: &str = "1";

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::BadRequest(msg) => write!(f, "bad request: {msg}"),
            ApiError::Forbidden(msg) => write!(f, "forbidden: {msg}"),
            ApiError::NotFound(msg) => write!(f, "not found: {msg}"),
            ApiError::ServerError(msg) => write!(f, "axum server error: {msg}"),
            ApiError::ServiceUnavailable(msg) => write!(f, "service unavailable: {msg}"),
        }
    }
}

impl Error for ApiError {}

impl ApiError {
    /// The answer to the request, its body what `draw` makes of the words for
    /// its sender. Why the node itself failed goes to its log alone: the
    /// store's own words name files on the operator's computer.
    pub(crate) fn answer<Body: IntoResponse>(self, draw: impl FnOnce(&str) -> Body) -> Response {
        let (status, message) = match self {
            ApiError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            ApiError::Forbidden(message) => (StatusCode::FORBIDDEN, message),
            ApiError::NotFound(message) => (StatusCode::NOT_FOUND, message),
            ApiError::ServiceUnavailable(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
            ApiError::ServerError(message) => {
                error!("The API could not answer a request: {message}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The node could not answer. Its log says why.".to_string(),
                )
            }
        };
        let mut response = (status, draw(&message)).into_response();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_static(RETRY_AFTER_SECONDS),
            );
        }
        response
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.answer(|message| Json(json!({ "error": message })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_service_unavailable_maps_to_503_with_retry_after() {
        let response = ApiError::ServiceUnavailable("busy".into()).into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers().get(header::RETRY_AFTER).unwrap(),
            RETRY_AFTER_SECONDS
        );
    }

    /// The store's words for a disk that returns wrong bytes.
    #[test]
    fn why_the_node_failed_is_not_told_to_the_one_who_asked() {
        let error = ApiError::ServerError(
            "Database error: Corruption: block checksum mismatch in /home/alice/store.db/60.sst"
                .into(),
        );
        let mut told = String::new();

        let response = error.answer(|message| told.push_str(message));

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(told, "The node could not answer. Its log says why.");
    }
}
