//! `/v1/documents`: what the Documents screen reads and writes. A server that cannot be
//! read and a model that cannot run are said, never shown as 0.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::documents::{DocumentService, DocumentSettings};
use crate::documents_store::DocumentSync;

const LIST_LIMIT: u32 = 200;
const MAX_SEEN_REQUEST: usize = 500;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn store_error(e: rusqlite::Error) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("store error: {e}"),
    )
}

fn service(state: &AppState, headers: &HeaderMap) -> Result<Arc<DocumentService>, Response> {
    authorize(state, headers)?;
    state.documents.clone().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Documents is not available",
        )
    })
}

/// `(status, reason)` of the source, from the settings and the last read.
pub(crate) fn source_status(
    settings: &DocumentSettings,
    sync: &DocumentSync,
    stale_after: Duration,
    now: DateTime<Utc>,
) -> (&'static str, Option<String>) {
    if settings.endpoint.is_none() {
        return (
            "not_connected",
            Some("the Paperless MCP URL or token is not set".to_string()),
        );
    }
    let old = |at: DateTime<Utc>| {
        now.signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age > stale_after)
    };
    match (&sync.error_kind, sync.last_success_at) {
        (Some(kind), _) => (
            if kind == "not_connected" {
                "not_connected"
            } else {
                "failed"
            },
            sync.error.clone(),
        ),
        (None, None) => ("pending", Some("not read yet".to_string())),
        (None, Some(at)) if old(at) => (
            "stale",
            Some("the last read is older than the stale limit".to_string()),
        ),
        (None, Some(_)) => ("ok", None),
    }
}

pub(crate) async fn get_documents(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let documents = match service(&state, &headers) {
        Ok(documents) => documents,
        Err(response) => return response,
    };
    match build(&state, &documents, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => store_error(e),
    }
}

fn build(
    state: &AppState,
    documents: &DocumentService,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let settings = documents.settings();
    let sync = state.store.document_sync()?;
    let (status, reason) = source_status(&settings, &sync, state.stale_after, now);
    let (ai, ai_reason) = documents.ai_status();
    // Counts are `null`, never 0, while no server was ever read.
    let counts = sync
        .cursor
        .is_some()
        .then(|| state.store.document_counts())
        .transpose()?;
    let web = settings
        .web_url
        .as_deref()
        .map(|url| url.trim_end_matches('/'));
    let items: Vec<Value> = state
        .store
        .documents(LIST_LIMIT, now - chrono::Duration::hours(1))?
        .into_iter()
        .map(|d| {
            json!({
                "id": d.id,
                "title": d.title,
                "correspondent": d.correspondent,
                "document_type": d.document_type,
                "tags": d.tags,
                "created": d.created,
                "added_at": d.added_at.to_rfc3339(),
                "snippet": d.snippet,
                // `null` while unclassified.
                "needs_action": d.needs_action,
                "reason": d.reason,
                "actions": d.actions,
                "new": !d.seen,
                "url": web.map(|web| format!("{web}/documents/{}/details", d.id)),
            })
        })
        .collect();
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "enabled": settings.enabled,
        "source": {
            "status": status,
            "error": reason,
            "last_success_at": sync.last_success_at.map(|t| t.to_rfc3339()),
        },
        "ai": {
            "status": ai,
            "reason": ai_reason,
            "model": settings.model,
            "pending": state.store.documents_pending()?,
        },
        "new_count": counts.map(|c| c.new),
        "needs_action_count": counts.map(|c| c.needs_action),
        "unclassified_count": counts.map(|c| c.unclassified),
        "items": items,
    }))
}

#[derive(Deserialize)]
pub(crate) struct SeenBody {
    ids: Vec<i64>,
}

pub(crate) async fn mark_seen(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SeenBody>,
) -> Response {
    if let Err(response) = service(&state, &headers) {
        return response;
    }
    if body.ids.is_empty() || body.ids.len() > MAX_SEEN_REQUEST {
        return error(StatusCode::BAD_REQUEST, "ids must hold 1 to 500 items");
    }
    match state.store.mark_documents_seen(&body.ids, Utc::now()) {
        Ok(found) => Json(json!({ "seen": found })).into_response(),
        Err(e) => store_error(e),
    }
}
