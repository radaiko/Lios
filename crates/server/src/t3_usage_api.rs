//! `/v1/t3-usage`: machines push their T3 Code usage; the app reads the estimate.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::{json, Value};

use crate::api::{authorize, token_matches, AppState};

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

fn upload_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "T3 usage is not enabled" })),
    )
        .into_response()
}

/// POST /v1/t3-usage — only the upload token is accepted.
pub async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let Some(expected) = state.t3_upload_token.as_deref() else {
        return upload_not_found();
    };
    match bearer(&headers) {
        Some(token) if token_matches(token, expected) => {}
        _ => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized" })),
            )
                .into_response()
        }
    }
    // Authentication is done before reading or parsing a potentially large body.
    let bytes =
        match axum::body::to_bytes(request.into_body(), crate::t3_usage::MAX_UPLOAD_BODY_BYTES)
            .await
        {
            Ok(bytes) => bytes,
            Err(_) => {
                return (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({ "error": "request body is too large" })),
                )
                    .into_response()
            }
        };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(body) => body,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("invalid T3 usage upload body: {e}") })),
            )
                .into_response()
        }
    };
    let mut upload = match crate::t3_usage::validate_upload(&body) {
        Ok(upload) => upload,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
        }
    };
    if let Some(pricing) = state.litellm_pricing.as_deref() {
        pricing.estimate(&upload.machine, &mut upload.buckets).await;
    }
    let now = Utc::now();
    match state.store.replace_t3_usage(
        &upload.machine,
        &upload.since_day,
        &upload.until_day,
        &upload.buckets,
        now,
    ) {
        Ok(()) => Json(json!({
            "accepted": upload.buckets.len(),
            "machine": upload.machine,
            "since_day": upload.since_day,
            "until_day": upload.until_day,
            "last_uploaded_at": now.to_rfc3339(),
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

/// GET /v1/t3-usage — the app token reads the summed periods and machines.
pub async fn get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.t3_upload_token.is_none() {
        return upload_not_found();
    }
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    match crate::t3_usage::build_usage(&state.store, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}
