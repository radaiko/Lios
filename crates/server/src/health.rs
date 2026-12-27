use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::start_of_day;
use crate::store::{HealthMeasurement, NewHealthMeasurement, Store};

pub const HEALTH_KIND: &str = "health";
pub const WEIGHT_METRIC: &str = "weight";
pub const MAX_BATCH: usize = 5000;

#[derive(Debug, Deserialize)]
struct HealthUploadRequest {
    #[serde(default)]
    measurements: Vec<HealthUploadItem>,
    #[serde(default)]
    deleted_ids: Vec<String>,
}

/// Validated body of `POST /v1/uploads/health`.
pub struct ValidatedHealthUpload {
    pub measurements: Vec<NewHealthMeasurement>,
    pub deleted_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HealthUploadItem {
    id: String,
    metric: String,
    value: f64,
    unit: String,
    measured_at: DateTime<Utc>,
}

/// Parse and validate an upload payload for `kind`.
pub fn validate_upload(kind: &str, body: &Value) -> Result<ValidatedHealthUpload, String> {
    if kind != HEALTH_KIND {
        return Err(format!("unknown upload kind: {kind}"));
    }
    let request: HealthUploadRequest =
        serde_json::from_value(body.clone()).map_err(|e| format!("invalid upload body: {e}"))?;
    if request.measurements.len() > MAX_BATCH {
        return Err(format!(
            "too many measurements in one batch (max {MAX_BATCH})"
        ));
    }
    if request.deleted_ids.len() > MAX_BATCH {
        return Err(format!(
            "too many deleted ids in one batch (max {MAX_BATCH})"
        ));
    }
    let mut out = Vec::with_capacity(request.measurements.len());
    for item in request.measurements {
        let id = item.id.trim();
        if id.is_empty() || id.len() > 200 {
            return Err("measurement id must be 1..=200 characters".to_string());
        }
        if item.metric != WEIGHT_METRIC {
            return Err(format!("unsupported metric: {}", item.metric));
        }
        if !item.unit.eq_ignore_ascii_case("kg") {
            return Err(format!(
                "unsupported unit for weight: {} (expected kg)",
                item.unit
            ));
        }
        if !item.value.is_finite() || item.value <= 0.0 || item.value >= 1000.0 {
            return Err(format!("invalid weight value: {}", item.value));
        }
        out.push(NewHealthMeasurement {
            client_id: id.to_string(),
            metric: item.metric,
            value: item.value,
            unit: "kg".to_string(),
            measured_at: item.measured_at,
        });
    }
    let mut deleted_ids = Vec::with_capacity(request.deleted_ids.len());
    for id in request.deleted_ids {
        let id = id.trim();
        if id.is_empty() || id.len() > 200 {
            return Err("deleted id must be 1..=200 characters".to_string());
        }
        if !deleted_ids.iter().any(|existing| existing == id) {
            deleted_ids.push(id.to_string());
        }
    }
    Ok(ValidatedHealthUpload {
        measurements: out,
        deleted_ids,
    })
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn measurement_json(m: &HealthMeasurement) -> Value {
    json!({
        "value": round2(m.value),
        "unit": m.unit,
        "measured_at": m.measured_at.to_rfc3339(),
    })
}

fn change_json(latest: &HealthMeasurement, baseline: &HealthMeasurement) -> Value {
    json!({
        "delta": round2(latest.value - baseline.value),
        "from": measurement_json(baseline),
        "to": measurement_json(latest),
    })
}

fn change_since(
    measurements: &[HealthMeasurement],
    latest: &HealthMeasurement,
    cutoff: DateTime<Utc>,
) -> Value {
    let baseline = measurements.iter().rev().find(|m| {
        m.client_id != latest.client_id
            && m.measured_at <= cutoff
            && m.measured_at < latest.measured_at
    });
    match baseline {
        Some(baseline) => change_json(latest, baseline),
        None => Value::Null,
    }
}

/// Build the Health tab payload from uploaded weight measurements.
pub fn build_latest(
    store: &Store,
    now: DateTime<Utc>,
    stale_after: Duration,
    tz: Tz,
) -> Result<Value, rusqlite::Error> {
    let measurements = store.health_measurements(HEALTH_KIND, WEIGHT_METRIC)?;
    let last_upload = store.last_upload(HEALTH_KIND)?;
    let latest = measurements.last();

    let status = match latest {
        None => "pending",
        Some(_) => match last_upload {
            Some(at) => {
                let age = now.signed_duration_since(at);
                let limit = chrono::Duration::from_std(stale_after)
                    .unwrap_or_else(|_| chrono::Duration::seconds(i64::MAX / 1000));
                if age <= limit {
                    "ok"
                } else {
                    "stale"
                }
            }
            None => "stale",
        },
    };

    let (changes, trend) = match latest {
        None => (Value::Null, Vec::new()),
        Some(latest) => {
            let today_cutoff = start_of_day(now, tz);
            let week_cutoff = now - chrono::Duration::days(7);
            let month_cutoff = now - chrono::Duration::days(30);
            let longer_baseline = measurements.first().filter(|first| {
                first.client_id != latest.client_id && first.measured_at < latest.measured_at
            });
            let changes = json!({
                "today": change_since(&measurements, latest, today_cutoff),
                "7_days": change_since(&measurements, latest, week_cutoff),
                "30_days": change_since(&measurements, latest, month_cutoff),
                "longer": longer_baseline.map(|first| change_json(latest, first)),
            });

            let today = now.with_timezone(&tz).date_naive();
            let first_day = today - chrono::Duration::days(29);
            let mut per_day: BTreeMap<NaiveDate, &HealthMeasurement> = BTreeMap::new();
            for m in &measurements {
                let day = m.measured_at.with_timezone(&tz).date_naive();
                if day >= first_day && day <= today {
                    per_day.insert(day, m);
                }
            }
            let trend: Vec<Value> = per_day
                .iter()
                .map(|(day, m)| {
                    json!({
                        "date": day.format("%Y-%m-%d").to_string(),
                        "value": round2(m.value),
                        "measured_at": m.measured_at.to_rfc3339(),
                    })
                })
                .collect();
            (changes, trend)
        }
    };

    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "stale_after_seconds": stale_after.as_secs(),
        "metric": WEIGHT_METRIC,
        "unit": "kg",
        "status": status,
        "last_uploaded_at": last_upload.map(|t| t.to_rfc3339()),
        "latest": latest.map(measurement_json),
        "changes": changes,
        "trend": trend,
    }))
}
