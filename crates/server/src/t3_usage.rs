//! Validation and aggregation for T3 Code token usage pushed by developer machines.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::store::Store;
use crate::t3_usage_store::{T3MachineRecord, T3UsageRow};

pub const MAX_BUCKETS: usize = 5000;
pub const MAX_NAME_LEN: usize = 200;
pub const MAX_RANGE_DAYS: i64 = 400;
/// Large enough for MAX_BUCKETS buckets with maximum-length, JSON-escaped names.
pub const MAX_UPLOAD_BODY_BYTES: usize = 32 * 1024 * 1024;
/// A machine is stale when its last upload is older than one hour.
pub const STALE_AFTER_SECS: i64 = 3600;

#[derive(Debug, Clone)]
pub struct T3Bucket {
    pub day: String,
    pub provider: String,
    pub model: String,
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_tokens: u64,
    /// Computed from LiteLLM rates for usage T3 left unpriced; `cost_usd` and
    /// `unpriced_tokens` keep what T3 reported.
    pub estimated_cost_usd: Option<f64>,
    /// What LiteLLM says was spent, for an alias without rates. An actual cost.
    pub litellm_spend_usd: Option<f64>,
}

impl T3Bucket {
    pub fn tokens(&self) -> u64 {
        self.uncached_input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_creation_tokens)
            .saturating_add(self.output_tokens)
    }
}

#[derive(Debug)]
pub struct ValidatedT3Upload {
    pub machine: String,
    pub since_day: String,
    pub until_day: String,
    pub buckets: Vec<T3Bucket>,
}

#[derive(Deserialize)]
struct UploadRequest {
    machine: String,
    since_day: String,
    until_day: String,
    buckets: Vec<RawBucket>,
}

#[derive(Deserialize)]
struct RawBucket {
    day: String,
    provider: String,
    model: String,
    uncached_input_tokens: i64,
    cached_input_tokens: i64,
    cache_creation_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: i64,
    cost_usd: f64,
    unpriced_tokens: i64,
}

pub(crate) fn parse_day(field: &str, raw: &str) -> Result<NaiveDate, String> {
    let day = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| format!("{field} must be a valid YYYY-MM-DD date"))?;
    if day.format("%Y-%m-%d").to_string() != raw {
        return Err(format!("{field} must be a valid YYYY-MM-DD date"));
    }
    Ok(day)
}

pub(crate) fn validate_name(field: &str, value: &str) -> Result<String, String> {
    if value.chars().any(char::is_control) {
        return Err(format!("{field} must not contain control characters"));
    }
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    if trimmed.len() > MAX_NAME_LEN {
        return Err(format!(
            "{field} is too long (max {MAX_NAME_LEN} characters)"
        ));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn nonneg(name: &str, value: i64) -> Result<u64, String> {
    if value < 0 {
        return Err(format!("{name} must not be negative"));
    }
    Ok(value as u64)
}

pub fn validate_upload(body: &Value) -> Result<ValidatedT3Upload, String> {
    let request: UploadRequest = serde_json::from_value(body.clone())
        .map_err(|e| format!("invalid T3 usage upload body: {e}"))?;
    if request.buckets.len() > MAX_BUCKETS {
        return Err(format!(
            "too many T3 usage buckets in one upload (max {MAX_BUCKETS})"
        ));
    }
    let machine = validate_name("machine", &request.machine)?;
    let since = parse_day("since_day", &request.since_day)?;
    let until = parse_day("until_day", &request.until_day)?;
    if since > until {
        return Err("since_day must not be after until_day".to_string());
    }
    if until.signed_duration_since(since).num_days() >= MAX_RANGE_DAYS {
        return Err(format!(
            "T3 usage day range must not exceed {MAX_RANGE_DAYS} days inclusive"
        ));
    }
    let mut seen = HashSet::new();
    let mut buckets = Vec::with_capacity(request.buckets.len());
    for raw in request.buckets {
        let day = parse_day("bucket day", &raw.day)?;
        if day < since || day > until {
            return Err("bucket day must be inside since_day..=until_day".to_string());
        }
        let provider = validate_name("provider", &raw.provider)?;
        let model = validate_name("model", &raw.model)?;
        if !raw.cost_usd.is_finite() || raw.cost_usd < 0.0 {
            return Err("cost_usd must be a finite number >= 0".to_string());
        }
        // Only one of two would be stored, after both had taken a share of a spend.
        if !seen.insert((raw.day.clone(), provider.clone(), model.clone())) {
            return Err("duplicate bucket in one upload".to_string());
        }
        buckets.push(T3Bucket {
            day: day.format("%Y-%m-%d").to_string(),
            provider,
            model,
            uncached_input_tokens: nonneg("uncached_input_tokens", raw.uncached_input_tokens)?,
            cached_input_tokens: nonneg("cached_input_tokens", raw.cached_input_tokens)?,
            cache_creation_tokens: nonneg("cache_creation_tokens", raw.cache_creation_tokens)?,
            output_tokens: nonneg("output_tokens", raw.output_tokens)?,
            reasoning_tokens: nonneg("reasoning_tokens", raw.reasoning_tokens)?,
            cost_usd: raw.cost_usd,
            unpriced_tokens: nonneg("unpriced_tokens", raw.unpriced_tokens)?,
            estimated_cost_usd: None,
            litellm_spend_usd: None,
        });
    }
    Ok(ValidatedT3Upload {
        machine,
        since_day: since.format("%Y-%m-%d").to_string(),
        until_day: until.format("%Y-%m-%d").to_string(),
        buckets,
    })
}

fn round_cost(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn row_tokens(row: &T3UsageRow) -> u64 {
    row.uncached_input_tokens
        .saturating_add(row.cached_input_tokens)
        .saturating_add(row.cache_creation_tokens)
        .saturating_add(row.output_tokens)
}

pub const COST_SOURCE_LITELLM: &str = "litellm_estimated";
pub const COST_SOURCE_SPEND: &str = "litellm_spend";

#[derive(Default)]
struct ModelTotal {
    tokens: u64,
    cost_usd: f64,
    estimated_cost_usd: Option<f64>,
    litellm_spend_usd: Option<f64>,
    unpriced_tokens: u64,
}

#[derive(Default)]
struct PeriodTotal {
    tokens: u64,
    output_tokens: u64,
    cost_usd: f64,
    estimated_cost_usd: f64,
    unpriced_tokens: u64,
    models: BTreeMap<(String, String), ModelTotal>,
}

impl PeriodTotal {
    fn add(&mut self, row: &T3UsageRow) {
        let tokens = row_tokens(row);
        self.tokens = self.tokens.saturating_add(tokens);
        self.output_tokens = self.output_tokens.saturating_add(row.output_tokens);
        // An estimate or a spend figure replaces the unpriced tokens of its row.
        let estimate = row.estimated_cost_usd;
        let spend = row.litellm_spend_usd;
        let cost = row.cost_usd + estimate.unwrap_or(0.0) + spend.unwrap_or(0.0);
        let unpriced = if estimate.is_some() || spend.is_some() {
            0
        } else {
            row.unpriced_tokens
        };
        self.cost_usd += cost;
        self.estimated_cost_usd += estimate.unwrap_or(0.0);
        self.unpriced_tokens = self.unpriced_tokens.saturating_add(unpriced);
        let model = self
            .models
            .entry((row.provider.clone(), row.model.clone()))
            .or_default();
        model.tokens = model.tokens.saturating_add(tokens);
        model.cost_usd += cost;
        if let Some(estimate) = estimate {
            *model.estimated_cost_usd.get_or_insert(0.0) += estimate;
        }
        if let Some(spend) = spend {
            *model.litellm_spend_usd.get_or_insert(0.0) += spend;
        }
        model.unpriced_tokens = model.unpriced_tokens.saturating_add(unpriced);
    }
}

fn period_json(rows: &[T3UsageRow], from: NaiveDate, to: NaiveDate) -> Value {
    let from_text = from.format("%Y-%m-%d").to_string();
    let to_text = to.format("%Y-%m-%d").to_string();
    let mut total = PeriodTotal::default();
    for row in rows {
        if row.day.as_str() >= from_text.as_str() && row.day.as_str() <= to_text.as_str() {
            total.add(row);
        }
    }
    let mut models: Vec<((String, String), ModelTotal)> = total.models.into_iter().collect();
    models.sort_by(|a, b| {
        b.1.cost_usd
            .partial_cmp(&a.1.cost_usd)
            .unwrap_or(Ordering::Equal)
            .then_with(|| b.1.tokens.cmp(&a.1.tokens))
            .then_with(|| a.0.cmp(&b.0))
    });
    let models: Vec<Value> = models
        .into_iter()
        .map(|((provider, model), values)| {
            let mut entry = json!({
                "provider": provider,
                "model": model,
                "tokens": values.tokens,
                "cost_usd": round_cost(values.cost_usd),
                "unpriced_tokens": values.unpriced_tokens,
            });
            // With any estimated part the whole is an estimate.
            if let Some(spend) = values.litellm_spend_usd {
                entry["cost_source"] = json!(COST_SOURCE_SPEND);
                entry["litellm_spend_usd"] = json!(round_cost(spend));
            }
            if let Some(estimate) = values.estimated_cost_usd {
                entry["cost_source"] = json!(COST_SOURCE_LITELLM);
                entry["estimated_cost_usd"] = json!(round_cost(estimate));
            }
            entry
        })
        .collect();
    json!({
        "since_day": from_text,
        "until_day": to_text,
        "tokens": total.tokens,
        "total_tokens": total.tokens,
        "output_tokens": total.output_tokens,
        "cost_usd": round_cost(total.cost_usd),
        "estimated_cost_usd": round_cost(total.estimated_cost_usd),
        "cost_incomplete": total.unpriced_tokens > 0,
        "unpriced_tokens": total.unpriced_tokens,
        "models": models,
    })
}

/// Build the app's `GET /v1/t3-usage` response from the stored uploads.
pub fn build_usage(store: &Store, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let (from, to) = usage_range(now);
    let rows = store.t3_usage_rows(&from, &to)?;
    Ok(usage_json(&rows, store.t3_usage_machines()?, now))
}

/// The inclusive day range the longest period covers.
pub(crate) fn usage_range(now: DateTime<Utc>) -> (String, String) {
    let today = now.date_naive();
    let month_start = today - chrono::Duration::days(29);
    (
        month_start.format("%Y-%m-%d").to_string(),
        today.format("%Y-%m-%d").to_string(),
    )
}

/// The periods and machines of a pushed-usage response (T3 and Hermes).
pub(crate) fn usage_json(
    rows: &[T3UsageRow],
    machines: Vec<T3MachineRecord>,
    now: DateTime<Utc>,
) -> Value {
    let today = now.date_naive();
    let week_start = today - chrono::Duration::days(6);
    let month_start = today - chrono::Duration::days(29);
    let machines_json: Vec<Value> = machines
        .into_iter()
        .map(|machine| {
            let uploaded = DateTime::parse_from_rfc3339(&machine.last_uploaded_at)
                .ok()
                .map(|at| at.with_timezone(&Utc));
            let stale = match uploaded {
                Some(at) => now.signed_duration_since(at).num_seconds() > STALE_AFTER_SECS,
                None => true,
            };
            json!({
                "name": machine.name,
                "last_uploaded_at": uploaded.map(|at| at.to_rfc3339()),
                "stale": stale,
            })
        })
        .collect();
    json!({
        "generated_at": now.to_rfc3339(),
        "periods": {
            "today": period_json(rows, today, today),
            "7_days": period_json(rows, week_start, today),
            "30_days": period_json(rows, month_start, today),
        },
        "machines": machines_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bucket(day: &str, provider: &str, model: &str, cost: f64, tokens: i64) -> Value {
        json!({
            "day": day,
            "provider": provider,
            "model": model,
            "uncached_input_tokens": tokens,
            "cached_input_tokens": 0,
            "cache_creation_tokens": 0,
            "output_tokens": 0,
            "reasoning_tokens": 0,
            "cost_usd": cost,
            "unpriced_tokens": 0,
        })
    }

    fn body(buckets: Vec<Value>) -> Value {
        json!({
            "machine": "laptop",
            "since_day": "2030-01-01",
            "until_day": "2030-01-10",
            "buckets": buckets,
        })
    }

    #[test]
    fn validate_rejects_bad_fields_and_ranges() {
        let mut bad = body(vec![bucket("2030-01-02", "claude", "claude-x", 0.5, 10)]);
        bad["machine"] = json!("");
        assert!(validate_upload(&bad).is_err());

        let mut bad = body(vec![bucket("2030-01-02", "claude", "claude-x", 0.5, 10)]);
        bad["machine"] = json!("lap\ntop");
        assert!(validate_upload(&bad).is_err());

        let mut bad = body(vec![bucket("2030-02-02", "claude", "claude-x", 0.5, 10)]);
        bad["until_day"] = json!("2030-01-10");
        assert!(validate_upload(&bad).is_err());

        let mut bad = body(vec![bucket("2030-01-02", "claude", "claude-x", 0.5, 10)]);
        bad["since_day"] = json!("2030-02-01");
        bad["until_day"] = json!("2030-01-01");
        assert!(validate_upload(&bad).is_err());

        let mut bad = body(vec![bucket("2030-01-02", "claude", "claude-x", -1.0, 10)]);
        bad["since_day"] = json!("2029-01-01");
        assert!(validate_upload(&bad).is_err());

        let bad = body(vec![bucket("2030-01-02", "claude", "claude-x", 0.5, -1)]);
        assert!(validate_upload(&bad).is_err());

        let mut bad = body(vec![bucket("2030-01-02", "claude", "claude-x", 0.5, 10)]);
        bad["since_day"] = json!("2030-01-02");
        bad["until_day"] = json!("2031-03-01");
        assert!(validate_upload(&bad).is_err());

        // 400 days inclusive is allowed; 401 is not.
        let mut at_max = body(vec![bucket("2029-01-01", "claude", "claude-x", 0.5, 10)]);
        at_max["since_day"] = json!("2029-01-01");
        at_max["until_day"] = json!("2030-02-04");
        assert!(validate_upload(&at_max).is_ok());
        let mut too_long = at_max.clone();
        too_long["until_day"] = json!("2030-02-05");
        assert!(validate_upload(&too_long).is_err());
    }

    #[test]
    fn validate_rejects_a_bucket_sent_twice() {
        let twice = body(vec![
            bucket("2030-01-02", "pi", "litellm/x", 0.0, 10),
            bucket("2030-01-02", "pi", " litellm/x", 0.0, 10),
        ]);
        assert!(validate_upload(&twice).is_err());
    }

    #[test]
    fn validate_accepts_reasoning_separately_from_output() {
        let mut value = body(vec![bucket("2030-01-02", "codex", "gpt-x", 0.25, 10)]);
        value["buckets"][0]["output_tokens"] = json!(20);
        value["buckets"][0]["reasoning_tokens"] = json!(7);
        let out = validate_upload(&value).unwrap();
        assert_eq!(out.buckets.len(), 1);
        assert_eq!(out.buckets[0].output_tokens, 20);
        assert_eq!(out.buckets[0].reasoning_tokens, 7);
        assert_eq!(
            row_tokens(&T3UsageRow {
                day: "2030-01-02".into(),
                provider: "codex".into(),
                model: "gpt-x".into(),
                uncached_input_tokens: 10,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 20,
                reasoning_tokens: 7,
                cost_usd: 0.25,
                unpriced_tokens: 0,
                estimated_cost_usd: None,
                litellm_spend_usd: None,
            }),
            30
        );
    }
}
