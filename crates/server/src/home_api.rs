//! `/v1/car` and `/v1/solar`. The values are the kinds of the connector contract, so
//! another source than Home Assistant can fill them. Missing data is `null`, never 0.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use lios_connector_sdk::{CarStatus, Reading, SolarStatus};
use lios_connectors::ha::{self, Section};
use serde::Serialize;
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::connectors::{Instance, HOME_ASSISTANT};
use crate::home::source_key;
use crate::home_store::{DailyValue, CHARGED, ODOMETER, SOLAR};

/// Days of history in a response.
const HISTORY_DAYS: u64 = 30;

pub(crate) async fn car(State(state): State<AppState>, headers: HeaderMap) -> Response {
    respond(&state, &headers, Section::Car)
}

pub(crate) async fn solar(State(state): State<AppState>, headers: HeaderMap) -> Response {
    respond(&state, &headers, Section::Solar)
}

fn respond(state: &AppState, headers: &HeaderMap, section: Section) -> Response {
    if let Err(resp) = authorize(state, headers) {
        return resp;
    }
    match build(state, section, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

fn build(state: &AppState, section: Section, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let enabled = state.is_enabled(HOME_ASSISTANT);
    let mut sources = Vec::new();
    if let Some(registry) = state.registry.as_ref().filter(|_| enabled) {
        for instance in registry.instances() {
            let mapped = match section {
                Section::Car => ha::has_car(&instance.roles),
                Section::Solar => ha::has_solar(&instance.roles),
            };
            if instance.enabled && mapped {
                sources.push(source(state, &instance, section, now)?);
            }
        }
    }
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "stale_after_seconds": state.stale_after.as_secs(),
        "enabled": enabled,
        "sources": sources,
    }))
}

/// `(status, error)` of an instance, from its last attempt.
pub(crate) fn instance_status(
    state: &AppState,
    name: &str,
    now: DateTime<Utc>,
) -> Result<(&'static str, Option<String>), rusqlite::Error> {
    let Some(latest) = state.store.latest_home(&source_key(name), false)? else {
        return Ok(("pending", None));
    };
    let old = (now - latest.fetched_at)
        .to_std()
        .is_ok_and(|age| age > state.stale_after);
    let status = match latest.outcome.as_str() {
        "ok" if old => "stale",
        "ok" => "ok",
        "not_connected" => "not_connected",
        _ => "failed",
    };
    Ok((status, latest.error))
}

fn source(
    state: &AppState,
    instance: &Instance,
    section: Section,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let key = source_key(&instance.name);
    let (status, error) = instance_status(state, &instance.name, now)?;
    let last_attempt = state.store.latest_home(&key, false)?;
    // Values read with another mapping are not shown as this one's.
    let last_ok = state.store.latest_home(&key, true)?.filter(|row| {
        row.payload
            .as_ref()
            .is_some_and(|p| p["roles"] == json!(instance.roles))
    });
    let fetched_at = last_ok.as_ref().map(|row| row.fetched_at);
    let stored = last_ok
        .and_then(|row| row.payload)
        .map(|p| p[section.as_str()].clone());
    // "Today" read on an earlier day is not today's.
    let local_date = |at: DateTime<Utc>| at.with_timezone(&state.tz).date_naive();
    let outdated = fetched_at.is_some_and(|at| local_date(at) != local_date(now));
    let expire = |reading: &mut Reading<f64>| {
        if outdated && reading.value.is_some() {
            *reading = Reading::failed("not read yet today");
        }
    };
    let values = match section {
        Section::Car => stored
            .and_then(|v| serde_json::from_value::<CarStatus>(v).ok())
            .map(|mut car| {
                expire(&mut car.charged_today_kwh);
                to_json(&car)
            }),
        Section::Solar => stored
            .and_then(|v| serde_json::from_value::<SolarStatus>(v).ok())
            .map(|mut solar| {
                expire(&mut solar.today_kwh);
                to_json(&solar)
            }),
    };
    let since = local_date(now)
        .checked_sub_days(chrono::Days::new(HISTORY_DAYS - 1))
        .unwrap_or_default();
    let days = |metric: &str| -> Result<Value, rusqlite::Error> {
        let rows = state.store.daily_values(&key, metric, since)?;
        Ok(rows
            .into_iter()
            .map(|DailyValue { date, value, unit }| {
                json!({ "date": date.to_string(), "value": value, "unit": unit })
            })
            .collect())
    };
    let mut body = json!({
        "source": instance.name,
        "status": status,
        "error": error,
        "fetched_at": fetched_at.map(|t| t.to_rfc3339()),
        "last_attempt_at": last_attempt.map(|row| row.fetched_at.to_rfc3339()),
        "values": values,
    });
    match section {
        Section::Car => {
            body["odometer_daily"] = days(ODOMETER)?;
            body["charged_daily"] = days(CHARGED)?;
        }
        Section::Solar => {
            body["daily"] = days(SOLAR)?;
            body["history_error"] = json!(state
                .home
                .as_ref()
                .and_then(|h| h.history_error(&instance.name)));
        }
    }
    Ok(body)
}

fn to_json<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}
