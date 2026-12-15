use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rly_core::ApiErrorBody;

use crate::state::DaemonState;

/// Constant-time byte-slice comparison to avoid timing side-channels on bearer token validation.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Extract a Bearer token from the `Authorization` header (`Bearer <token>`).
pub fn extract_bearer_header(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Validate a request token against the daemon's active bearer token.
pub fn is_valid_token(expected: &str, candidate: Option<&str>) -> bool {
    match candidate {
        Some(tok) if !tok.is_empty() => constant_time_eq(expected.as_bytes(), tok.as_bytes()),
        _ => false,
    }
}

/// Standard `401 Unauthorized` JSON response for missing or invalid bearer tokens.
pub fn unauthorized_response() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ApiErrorBody {
            error: "unauthorized: missing or invalid bearer token".to_string(),
            code: Some("unauthorized".to_string()),
        }),
    )
        .into_response()
}

/// Axum middleware enforcing `Authorization: Bearer <token>` on `/api/v1/*` and `/rpc`.
pub async fn require_bearer_auth(
    State(state): State<Arc<DaemonState>>,
    request: Request,
    next: Next,
) -> Response {
    let provided = extract_bearer_header(request.headers());
    if !is_valid_token(&state.lock_info.token, provided) {
        return unauthorized_response();
    }
    next.run(request).await
}
