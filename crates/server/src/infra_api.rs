//! `/v1/infrastructure`: the status of each source and the problems of all of them. A
//! source that was not reached is said so; it never counts as "no problems".

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use lios_connector_sdk::{InfraFinding, Severity};
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::connectors::{descriptor, CheckEntry, FieldKind, Registry};
use crate::infra_config::{Setup, CHECKS, CHECK_FIELDS, INFRA};

/// Days of counts in a response.
const HISTORY_DAYS: u64 = 30;

pub(crate) struct SourceState {
    pub status: &'static str,
    pub error: Option<String>,
    pub fetched_at: Option<DateTime<Utc>>,
    pub attempt_at: Option<DateTime<Utc>>,
    /// The last known findings.
    pub findings: Vec<InfraFinding>,
}

impl SourceState {
    fn empty(status: &'static str, error: Option<String>) -> Self {
        Self {
            status,
            error,
            fetched_at: None,
            attempt_at: None,
            findings: Vec::new(),
        }
    }
}

pub(crate) fn source_state(
    state: &AppState,
    registry: &Registry,
    id: &str,
    now: DateTime<Utc>,
) -> Result<SourceState, rusqlite::Error> {
    let target = match registry.infra_setup(id) {
        Setup::Off => return Ok(SourceState::empty("disabled", None)),
        Setup::NotConfigured => return Ok(SourceState::empty("not_configured", None)),
        Setup::Incomplete(why) => return Ok(SourceState::empty("not_connected", Some(why))),
        Setup::Ready { target, .. } => target,
    };
    let Some(mut stored) = state.store.infra_state(id)?.filter(|s| s.target == target) else {
        return Ok(SourceState::empty("pending", None));
    };
    let age = |at: DateTime<Utc>| (now - at).to_std().unwrap_or_default();
    let status = match stored.outcome.as_str() {
        "ok" if age(stored.attempt_at) > state.stale_after => "stale",
        "ok" => "ok",
        "not_connected" => "not_connected",
        _ => "failed",
    };
    let mut error = stored.error.take();
    if status == "stale" {
        error = Some("not read recently".to_string());
    }
    // A check that was removed or switched off is gone at once, a new one is pending.
    let mut status = status;
    if id == CHECKS {
        let names: Vec<String> = registry
            .checks()
            .into_iter()
            .filter(|c| c.enabled)
            .map(|c| c.name)
            .collect();
        stored.findings.retain(|f| names.contains(&f.name));
        if status == "ok"
            && names
                .iter()
                .any(|n| !stored.findings.iter().any(|f| &f.name == n))
        {
            status = "pending";
        }
    }
    Ok(SourceState {
        status,
        error,
        fetched_at: stored.fetched_at,
        attempt_at: Some(stored.attempt_at),
        findings: stored.findings,
    })
}

/// Each service check as the settings page shows it, like a Home Assistant instance.
pub(crate) fn checks_json(
    state: &AppState,
    registry: &Registry,
) -> Result<Vec<Value>, rusqlite::Error> {
    let source = source_state(state, registry, CHECKS, Utc::now())?;
    Ok(registry
        .checks()
        .iter()
        .map(|check| check_json(check, &source))
        .collect())
}

fn check_json(check: &CheckEntry, source: &SourceState) -> Value {
    let found = source.findings.iter().find(|f| f.name == check.name);
    let (status, error) = if !check.enabled {
        ("disabled", None)
    } else if check.value("url").0.is_none() {
        ("not_connected", Some("no URL is set".to_string()))
    } else {
        match found {
            Some(f) if f.severity == Severity::Ok && source.status == "stale" => ("stale", None),
            Some(f) if f.severity == Severity::Ok => ("ok", None),
            Some(f) => ("failed", Some(f.detail.clone())),
            None => ("pending", None),
        }
    };
    let fields: Vec<Value> = CHECK_FIELDS
        .iter()
        .map(|field| {
            let (value, from) = check.value(field.key);
            json!({
                "key": field.key,
                "label": field.label,
                "kind": field.kind.as_str(),
                "source": from.as_str(),
                "value": value.filter(|_| field.kind != FieldKind::Secret),
            })
        })
        .collect();
    json!({
        "name": check.name,
        "enabled": check.enabled,
        "source": check.source.as_str(),
        "status": status,
        "error": error,
        "fields": fields,
        "roles": [],
    })
}

pub(crate) async fn get_infrastructure(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(registry) = &state.registry else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "connector settings are not available" })),
        )
            .into_response();
    };
    match build(&state, registry, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

fn build(
    state: &AppState,
    registry: &Registry,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let mut sources = Vec::new();
    let mut problems: Vec<(InfraFinding, bool)> = Vec::new();
    let mut healthy = Vec::new();
    let (mut configured, mut unreached) = (0, 0);
    for id in INFRA {
        let source = source_state(state, registry, id, now)?;
        let current = source.status == "ok";
        if !matches!(source.status, "disabled" | "not_configured") {
            configured += 1;
            unreached += u32::from(!current);
        }
        let count = |severity| {
            source
                .findings
                .iter()
                .filter(|f| f.severity == severity)
                .count()
        };
        sources.push(json!({
            "id": id,
            "name": descriptor(id).map_or(id, |d| d.name),
            "status": source.status,
            "error": source.error,
            "fetched_at": source.fetched_at.map(|t| t.to_rfc3339()),
            "last_attempt_at": source.attempt_at.map(|t| t.to_rfc3339()),
            "counts": {
                "failed": count(Severity::Failed),
                "warning": count(Severity::Warning),
                "ok": if current { count(Severity::Ok) } else { 0 },
            },
        }));
        for finding in source.findings {
            if finding.severity != Severity::Ok {
                problems.push((finding, !current));
            } else if current {
                // Old good news is not good news.
                healthy.push(finding);
            }
        }
    }
    problems.sort_by(|(a, _), (b, _)| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });
    healthy.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
    let failed = problems
        .iter()
        .filter(|(f, _)| f.severity == Severity::Failed)
        .count();
    let counts = json!({
        "failed": failed,
        "warning": problems.len() - failed,
        "open": problems.len(),
        "ok": healthy.len(),
        "configured": configured,
        "unreached": unreached,
    });
    let problems: Vec<Value> = problems
        .into_iter()
        .map(|(finding, outdated)| {
            let mut value = serde_json::to_value(finding).unwrap_or(Value::Null);
            value["outdated"] = json!(outdated);
            value
        })
        .collect();
    let since = now
        .with_timezone(&state.tz)
        .date_naive()
        .checked_sub_days(chrono::Days::new(HISTORY_DAYS - 1))
        .unwrap_or_default();
    let daily: Vec<Value> = state
        .store
        .infra_days(since)?
        .into_iter()
        .map(|d| {
            json!({ "date": d.date, "source": d.source, "failed": d.failed, "warning": d.warning })
        })
        .collect();
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "stale_after_seconds": state.stale_after.as_secs(),
        "sources": sources,
        "problems": problems,
        "healthy": healthy,
        "counts": counts,
        "daily": daily,
    }))
}
