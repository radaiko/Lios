//! Validation and aggregation for Hermes Agent token usage pushed by the Hermes hosts.
//!
//! The periods have the same shape as T3 usage, so the same summing is used.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::litellm_pricing::ALIAS_PREFIX;
use crate::store::Store;
use crate::t3_usage::{nonneg, parse_day, usage_json, usage_range, validate_name};

pub use crate::t3_usage::{MAX_BUCKETS, MAX_NAME_LEN, MAX_RANGE_DAYS, MAX_UPLOAD_BODY_BYTES};

#[derive(Debug, Clone)]
pub struct HermesBucket {
    pub day: String,
    pub provider: String,
    pub model: String,
    /// Uncached input; the two cache counts are separate.
    pub input_tokens: u64,
    /// Includes the reasoning tokens.
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub estimated_cost_usd: f64,
    pub actual_cost_usd: f64,
    /// Empty when Hermes recorded none.
    pub cost_status: String,
    pub cost_source: String,
    /// Computed from LiteLLM rates when Hermes has no trustworthy cost.
    pub litellm_cost_usd: Option<f64>,
    /// What LiteLLM says was spent, for an alias without rates. An actual cost.
    pub litellm_spend_usd: Option<f64>,
}

impl HermesBucket {
    pub fn tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// The model without the `litellm/` prefix.
    pub fn alias(&self) -> &str {
        self.model.strip_prefix(ALIAS_PREFIX).unwrap_or(&self.model)
    }

    pub fn via_litellm(&self) -> bool {
        self.provider == "litellm" || self.model.starts_with(ALIAS_PREFIX)
    }

    /// Hermes writes 0.0 for a model it cannot price, so a cost counts only when both
    /// the status and the source name one. Zero then means a free model.
    pub fn has_trusted_cost(&self) -> bool {
        let known = |v: &str| !matches!(v, "" | "unknown" | "none");
        known(&self.cost_status) && known(&self.cost_source)
    }

    /// The cost Hermes itself reported. The collector keeps one of the two per row, so
    /// in a bucket they cover different usage and add up.
    pub fn reported_cost_usd(&self) -> f64 {
        if !self.has_trusted_cost() {
            0.0
        } else {
            self.actual_cost_usd + self.estimated_cost_usd
        }
    }
}

#[derive(Debug)]
pub struct ValidatedHermesUpload {
    pub machine: String,
    pub since_day: String,
    pub until_day: String,
    pub buckets: Vec<HermesBucket>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadRequest {
    machine: String,
    since_day: String,
    until_day: String,
    buckets: Vec<RawBucket>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBucket {
    day: String,
    provider: String,
    model: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    reasoning_tokens: i64,
    estimated_cost_usd: f64,
    actual_cost_usd: f64,
    cost_status: String,
    cost_source: String,
}

/// Like a name, but empty is allowed.
fn validate_label(field: &str, value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    validate_name(field, value)
}

fn cost(field: &str, value: f64) -> Result<f64, String> {
    if !value.is_finite() || value < 0.0 {
        return Err(format!("{field} must be a finite number >= 0"));
    }
    Ok(value)
}

pub fn validate_upload(body: &Value) -> Result<ValidatedHermesUpload, String> {
    let request = UploadRequest::deserialize(body)
        .map_err(|e| format!("invalid Hermes usage upload body: {e}"))?;
    if request.buckets.len() > MAX_BUCKETS {
        return Err(format!(
            "too many Hermes usage buckets in one upload (max {MAX_BUCKETS})"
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
            "Hermes usage day range must not exceed {MAX_RANGE_DAYS} days inclusive"
        ));
    }
    let mut seen = HashSet::new();
    let mut buckets = Vec::with_capacity(request.buckets.len());
    for raw in request.buckets {
        let day = parse_day("bucket day", &raw.day)?;
        if day < since || day > until {
            return Err("bucket day must be inside since_day..=until_day".to_string());
        }
        let bucket = HermesBucket {
            day: raw.day,
            provider: validate_name("provider", &raw.provider)?,
            model: validate_name("model", &raw.model)?,
            input_tokens: nonneg("input_tokens", raw.input_tokens)?,
            output_tokens: nonneg("output_tokens", raw.output_tokens)?,
            cache_read_tokens: nonneg("cache_read_tokens", raw.cache_read_tokens)?,
            cache_write_tokens: nonneg("cache_write_tokens", raw.cache_write_tokens)?,
            reasoning_tokens: nonneg("reasoning_tokens", raw.reasoning_tokens)?,
            estimated_cost_usd: cost("estimated_cost_usd", raw.estimated_cost_usd)?,
            actual_cost_usd: cost("actual_cost_usd", raw.actual_cost_usd)?,
            cost_status: validate_label("cost_status", &raw.cost_status)?,
            cost_source: validate_label("cost_source", &raw.cost_source)?,
            litellm_cost_usd: None,
            litellm_spend_usd: None,
        };
        let key = (
            bucket.day.clone(),
            bucket.provider.clone(),
            bucket.model.clone(),
            bucket.cost_status.clone(),
            bucket.cost_source.clone(),
        );
        if !seen.insert(key) {
            return Err("duplicate bucket in one upload".to_string());
        }
        buckets.push(bucket);
    }
    Ok(ValidatedHermesUpload {
        machine,
        since_day: request.since_day,
        until_day: request.until_day,
        buckets,
    })
}

/// Build the app's `GET /v1/hermes-usage` response from the stored uploads.
pub fn build_usage(store: &Store, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let (from, to) = usage_range(now);
    let rows = store.hermes_usage_rows(&from, &to)?;
    Ok(usage_json(&rows, store.hermes_usage_machines()?, now))
}
