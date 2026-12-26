use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::store::{SnapshotRow, Store};

pub const PROVIDERS: [&str; 3] = ["openrouter", "claude", "codex"];

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub app_token: Arc<String>,
    pub stale_after: Duration,
    /// Timezone for server-side day and month boundaries (env LIOS_TZ).
    pub tz: Tz,
}

impl AppState {
    pub fn new(store: Arc<Store>, app_token: String, stale_after: Duration, tz: Tz) -> Self {
        Self {
            store,
            app_token: Arc::new(app_token),
            stale_after,
            tz,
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
            let derived = derived_for(state, provider, &values, now)?;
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
            let derived = derived_for(state, provider, &values, now)?;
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

/// Start of the local day containing `now`, expressed in UTC.
fn start_of_day(now: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let local = now.with_timezone(&tz);
    let naive = local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time");
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or(now)
}

/// Server-derived fields per provider.
///
/// OpenRouter: account spend today = difference of `total_usage` between snapshots,
/// using the configured `LIOS_TZ` day boundary (default UTC); `None` (JSON null) when
/// there are not two snapshots to compare, so the app never shows a fabricated zero.
/// Request counts for the last 7 completed UTC days and the current UTC month are read
/// from the stored per-day series (activity endpoint days are UTC and exclude today).
/// When the management key is missing or rejected both are null with
/// `needs_management_key: true`, never 0.
///
/// Codex: per-day request/token series merged across snapshots (the latest reading of
/// each date wins; snapshot rows themselves stay append-only), plus today and the last
/// 7 days using the configured timezone. LiteLLM's own dates are UTC.
fn derived_for(
    state: &AppState,
    provider: &str,
    values: &Option<lios_connector_sdk::ProviderValues>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, rusqlite::Error> {
    match provider {
        "openrouter" => derived_openrouter(state, values, now),
        "codex" => derived_codex(state, now),
        _ => Ok(None),
    }
}

fn derived_openrouter(
    state: &AppState,
    values: &Option<lios_connector_sdk::ProviderValues>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, rusqlite::Error> {
    let Some(values) = values else {
        return Ok(None);
    };

    let account_today = match (values.total_usage, state.store.last_ok("openrouter")?) {
        (Some(latest_total), Some(latest_row)) => {
            let points = state.store.usage_points("openrouter")?;
            spend_since(
                &points,
                latest_row.fetched_at,
                latest_total,
                start_of_day(now, state.tz),
            )
        }
        _ => Value::Null,
    };

    let mut requests_week = Value::Null;
    let mut requests_month = Value::Null;
    if !values.needs_management_key {
        if let Some((covered_from, covered_to)) = state.store.daily_coverage("openrouter")? {
            // Activity days are UTC and cover completed days only (today is never in it).
            let today = now.date_naive();
            let yesterday = today - chrono::Duration::days(1);
            let to_text = yesterday.format("%Y-%m-%d").to_string();

            let week_from_date = today - chrono::Duration::days(7);
            let week_from = week_from_date.format("%Y-%m-%d").to_string();
            if covered_to.as_str() >= to_text.as_str() {
                let (week_requests, _) =
                    state.store.daily_sum("openrouter", &week_from, &to_text)?;
                requests_week = json!({
                    "from": week_from,
                    "to": to_text,
                    "requests": week_requests,
                });
            }

            let month_from_date =
                NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
            let month_from = month_from_date.format("%Y-%m-%d").to_string();
            if month_from_date <= yesterday {
                let (month_requests, _) =
                    state.store.daily_sum("openrouter", &month_from, &to_text)?;
                let complete = covered_from.as_str() <= month_from.as_str()
                    && covered_to.as_str() >= to_text.as_str();
                requests_month = json!({
                    "from": month_from,
                    "to": to_text,
                    "requests": month_requests,
                    "complete": complete,
                });
            } else {
                // The 1st of a month: no completed day of this month exists yet.
                requests_month = json!({
                    "from": month_from,
                    "to": month_from,
                    "requests": 0,
                    "complete": true,
                });
            }
        }
    }

    Ok(Some(json!({
        "account_spend_today": account_today,
        "needs_management_key": values.needs_management_key,
        "requests_week": requests_week,
        "requests_month": requests_month,
    })))
}

const CODEX_MERGE_SNAPSHOTS: u32 = 5000;

fn derived_codex(state: &AppState, now: DateTime<Utc>) -> Result<Option<Value>, rusqlite::Error> {
    // Newest snapshot first: the first time a date is seen is its latest reading.
    let mut merged: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for row in state
        .store
        .ok_snapshots_desc("codex", CODEX_MERGE_SNAPSHOTS)?
    {
        let Some(values) = row.values else {
            continue;
        };
        for day in values.daily {
            merged.entry(day.date).or_insert((day.requests, day.tokens));
        }
    }
    if merged.is_empty() {
        return Ok(None);
    }

    let daily: Vec<Value> = merged
        .iter()
        .map(|(date, (requests, tokens))| {
            json!({ "date": date, "requests": requests, "tokens": tokens })
        })
        .collect();

    let today_date = now.with_timezone(&state.tz).date_naive();
    let today_text = today_date.format("%Y-%m-%d").to_string();
    let today = merged.get(&today_text).map(
        |(requests, tokens)| json!({ "date": today_text, "requests": requests, "tokens": tokens }),
    );

    let from_date = today_date - chrono::Duration::days(6);
    let from_text = from_date.format("%Y-%m-%d").to_string();
    let mut week_requests = 0u64;
    let mut week_tokens = 0u64;
    for (date, (requests, tokens)) in &merged {
        if date.as_str() >= from_text.as_str() && date.as_str() <= today_text.as_str() {
            week_requests += requests;
            week_tokens += tokens;
        }
    }
    let last_7_days = json!({
        "from": from_text,
        "to": today_text,
        "requests": week_requests,
        "tokens": week_tokens,
    });

    Ok(Some(json!({
        "daily": daily,
        "today": today.unwrap_or(Value::Null),
        "last_7_days": last_7_days,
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
