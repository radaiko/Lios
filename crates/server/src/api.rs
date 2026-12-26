use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::store::{SnapshotRow, Store};

pub const PROVIDERS: [&str; 3] = ["openrouter", "claude", "codex"];

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub app_token: Arc<String>,
    pub stale_after: Duration,
}

impl AppState {
    pub fn new(store: Arc<Store>, app_token: String, stale_after: Duration) -> Self {
        Self {
            store,
            app_token: Arc::new(app_token),
            stale_after,
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/ai-usage/latest", get(latest))
        .route("/v1/ai-usage/history", get(history))
        .with_state(state)
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// Constant-time comparison of the presented bearer token with the configured one.
fn token_matches(presented: &str, expected: &str) -> bool {
    let a = presented.as_bytes();
    let b = expected.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u8;
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0 && !expected.is_empty()
}

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(token) if token_matches(token, &state.app_token) => Ok(()),
        _ => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()),
    }
}

async fn latest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let now = Utc::now();
    match build_latest(&state, now) {
        Ok(body) => Json(body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

pub fn build_latest(state: &AppState, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let mut sources = Vec::new();
    for provider in PROVIDERS {
        sources.push(build_source(state, provider, now)?);
    }
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "stale_after_seconds": state.stale_after.as_secs(),
        "sources": sources,
    }))
}

fn build_source(
    state: &AppState,
    provider: &str,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let latest = state.store.latest_attempt(provider)?;
    let last_ok = state.store.last_ok(provider)?;

    let Some(latest_row) = latest else {
        return Ok(json!({
            "provider": provider,
            "status": "pending",
            "fetched_at": Value::Null,
            "last_attempt_at": Value::Null,
            "error": Value::Null,
            "values": Value::Null,
            "derived": Value::Null,
        }));
    };

    match latest_row.outcome.as_str() {
        "ok" => {
            let age = now.signed_duration_since(latest_row.fetched_at);
            let stale = age.to_std().map(|d| d > state.stale_after).unwrap_or(false);
            let values = latest_row.values.clone();
            let derived = derived_for(state, provider, &values)?;
            Ok(source_json(
                provider,
                if stale { "stale" } else { "ok" },
                Some(latest_row.fetched_at),
                Some(latest_row.fetched_at),
                latest_row.error.as_deref(),
                values,
                derived,
            ))
        }
        "not_connected" => Ok(source_json(
            provider,
            "not_connected",
            None,
            Some(latest_row.fetched_at),
            latest_row.error.as_deref(),
            None,
            None,
        )),
        _ => {
            // Failed attempt: keep the last good values available, labelled failed.
            let good: Option<SnapshotRow> = last_ok;
            let fetched_at = good.as_ref().map(|r| r.fetched_at);
            let values = good.and_then(|r| r.values);
            let derived = derived_for(state, provider, &values)?;
            Ok(source_json(
                provider,
                "failed",
                fetched_at,
                Some(latest_row.fetched_at),
                latest_row.error.as_deref(),
                values,
                derived,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn source_json(
    provider: &str,
    status: &str,
    fetched_at: Option<DateTime<Utc>>,
    last_attempt_at: Option<DateTime<Utc>>,
    error: Option<&str>,
    values: Option<lios_connector_sdk::ProviderValues>,
    derived: Option<Value>,
) -> Value {
    json!({
        "provider": provider,
        "status": status,
        "fetched_at": fetched_at.map(|t| t.to_rfc3339()),
        "last_attempt_at": last_attempt_at.map(|t| t.to_rfc3339()),
        "error": error,
        "values": values,
        "derived": derived,
    })
}

/// OpenRouter account spend per UTC day / month = difference of `total_usage` between
/// snapshots. `None` (JSON null) when there are not two snapshots to compare, so the app
/// never shows a fabricated zero.
fn derived_for(
    state: &AppState,
    provider: &str,
    values: &Option<lios_connector_sdk::ProviderValues>,
) -> Result<Option<Value>, rusqlite::Error> {
    if provider != "openrouter" {
        return Ok(None);
    }
    let Some(values) = values else {
        return Ok(None);
    };
    let (Some(latest_total), Some(latest_row)) =
        (values.total_usage, state.store.last_ok(provider)?)
    else {
        return Ok(None);
    };
    let points = state.store.usage_points(provider)?;
    let now = latest_row.fetched_at;
    let day_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap_or(now);
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now);

    let today = spend_since(&points, now, latest_total, day_start);
    let month = spend_since(&points, now, latest_total, month_start);

    Ok(Some(json!({
        "account_spend_today": today,
        "account_spend_this_month": month,
    })))
}

fn spend_since(
    points: &[(DateTime<Utc>, f64)],
    latest_at: DateTime<Utc>,
    latest_total: f64,
    start: DateTime<Utc>,
) -> Value {
    // Baseline: the last snapshot before the period start, else the earliest inside it.
    let baseline = points
        .iter()
        .rev()
        .find(|(at, _)| *at < start)
        .or_else(|| points.iter().find(|(at, _)| *at >= start));

    match baseline {
        Some((baseline_at, baseline_total))
            if *baseline_at < latest_at && *baseline_total <= latest_total =>
        {
            let diff = ((latest_total - baseline_total) * 1e6).round() / 1e6;
            json!({
                "amount": diff,
                "currency": "usd",
                "baseline_at": baseline_at.to_rfc3339(),
                "approximate": *baseline_at < start,
            })
        }
        _ => Value::Null,
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    provider: Option<String>,
    limit: Option<u32>,
}

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let provider = query.provider.unwrap_or_else(|| "openrouter".to_string());
    if !PROVIDERS.contains(&provider.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown provider" })),
        )
            .into_response();
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    match state.store.history(&provider, limit) {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        "provider": r.provider,
                        "fetched_at": r.fetched_at.to_rfc3339(),
                        "outcome": r.outcome,
                        "error": r.error,
                        "values": r.values,
                    })
                })
                .collect();
            Json(json!({ "provider": provider, "snapshots": items })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}
