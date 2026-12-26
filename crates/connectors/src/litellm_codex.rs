//! Codex traffic via the LiteLLM proxy.
//!
//! Endpoint the connector key must be allowed to read:
//!   GET {LITELLM_BASE_URL}/user/daily/activity?start_date=YYYY-MM-DD&end_date=YYYY-MM-DD&page=N
//!
//! The response lists per-day request and token counts, broken down by model. For each
//! model entry the numbers live under `metrics` (`api_requests`, `total_tokens`, ...);
//! alongside it are `metadata` and `api_key_breakdown`. The response is paginated via
//! `metadata {page, total_pages, has_more}`; all pages are followed.
//!
//! Only traffic routed through LiteLLM is visible; this connector counts models under
//! `chatgpt/*`. LiteLLM's dates are its own (UTC). The connector keeps the per-day
//! series for the last 30 days so days missed while the server was down are filled in
//! on the next fetch. It reports no plan limits (limit percentages are out of scope).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use lios_connector_sdk::{
    get_json, ConnectionStatus, Connector, ConnectorError, DailyUsage, ErrorKind, ProviderValues,
};
use serde_json::Value;

const ACTIVITY_PATH: &str = "/user/daily/activity";
const WINDOW_DAYS: i64 = 30;
const MAX_PAGES: u64 = 100;

#[derive(Clone)]
pub struct LiteLlmCodexConnector {
    base_url: Option<String>,
    api_key: Option<String>,
}

impl LiteLlmCodexConnector {
    pub fn new(base_url: Option<String>, api_key: Option<String>) -> Self {
        let base_url = base_url
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty());
        let api_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        Self { base_url, api_key }
    }
}

#[async_trait::async_trait]
impl Connector for LiteLlmCodexConnector {
    fn id(&self) -> &'static str {
        "litellm-codex"
    }

    fn provider(&self) -> &'static str {
        "codex"
    }

    fn connection(&self) -> ConnectionStatus {
        if self.base_url.is_none() {
            return ConnectionStatus::not_connected("LITELLM_BASE_URL is not set");
        }
        if self.api_key.is_none() {
            return ConnectionStatus::not_connected("LITELLM_API_KEY is not set");
        }
        ConnectionStatus::ready()
    }

    async fn fetch(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        let base_url = self.base_url.as_deref().ok_or_else(|| {
            ConnectorError::new(
                ErrorKind::NotConfigured,
                None,
                "LITELLM_BASE_URL is not set",
            )
        })?;
        let key = self.api_key.as_deref().ok_or_else(|| {
            ConnectorError::new(ErrorKind::NotConfigured, None, "LITELLM_API_KEY is not set")
        })?;
        let today = now.date_naive();
        let start = today - Duration::days(WINDOW_DAYS - 1);

        let mut merged: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        let mut page: u64 = 1;
        loop {
            let url = format!(
                "{base_url}{ACTIVITY_PATH}?start_date={}&end_date={}&page={page}",
                start.format("%Y-%m-%d"),
                today.format("%Y-%m-%d")
            );
            let payload = get_json(
                http,
                &url,
                "LiteLLM GET /user/daily/activity",
                Some(key),
                &[],
            )
            .await
            .map_err(|e| {
                if matches!(e.kind, ErrorKind::Unauthorized | ErrorKind::Forbidden) {
                    ConnectorError::new(
                        e.kind,
                        e.status,
                        format!(
                            "{} (the LiteLLM key must be allowed to read GET /user/daily/activity)",
                            e.message
                        ),
                    )
                } else {
                    e
                }
            })?;
            let parsed = parse_litellm_page(&payload)?;
            for day in parsed.days {
                let entry = merged.entry(day.date).or_insert((0, 0));
                entry.0 += day.requests;
                entry.1 += day.tokens;
            }
            if !parsed.has_more {
                break;
            }
            if page >= MAX_PAGES {
                return Err(ConnectorError::parse(format!(
                    "LiteLLM /user/daily/activity: more than {MAX_PAGES} pages"
                )));
            }
            page += 1;
        }

        let daily: Vec<DailyUsage> = merged
            .into_iter()
            .map(|(date, (requests, tokens))| DailyUsage {
                date,
                requests,
                tokens,
            })
            .collect();

        let mut details = vec![
            "Counts chatgpt/* traffic routed through LiteLLM only".to_string(),
            format!(
                "Per-day series for {} to {} (LiteLLM dates are UTC)",
                start.format("%Y-%m-%d"),
                today.format("%Y-%m-%d")
            ),
        ];
        if daily.is_empty() {
            details.push("No chatgpt/* traffic in the returned range".to_string());
        }

        Ok(ProviderValues {
            provider: "codex".to_string(),
            daily,
            details,
            ..Default::default()
        })
    }
}

/// One page of `/user/daily/activity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LitellmPage {
    pub days: Vec<DailyUsage>,
    pub has_more: bool,
}

fn metric_u64(metrics: &Value, key: &str) -> Option<u64> {
    let value = metrics.get(key)?;
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    // Some JSON writers emit whole numbers as floats.
    let f = value.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
        Some(f as u64)
    } else {
        None
    }
}

/// Parse one page of a `/user/daily/activity` response.
///
/// A `chatgpt/*` model entry whose metrics are missing or unreadable is a parse
/// failure (never counted as zero).
pub fn parse_litellm_page(payload: &Value) -> Result<LitellmPage, ConnectorError> {
    let results = payload
        .get("results")
        .and_then(|r| r.as_array())
        .or_else(|| payload.as_array())
        .ok_or_else(|| {
            ConnectorError::parse("LiteLLM /user/daily/activity: missing results array")
        })?;

    let mut by_date: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for row in results {
        let date = row
            .get("date")
            .and_then(|d| d.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ConnectorError::parse("LiteLLM /user/daily/activity: result without date")
            })?;

        let Some(models) = row
            .get("breakdown")
            .and_then(|b| b.get("models"))
            .and_then(|m| m.as_object())
        else {
            continue;
        };

        for (name, entry) in models {
            if !name.starts_with("chatgpt/") {
                continue;
            }
            let metrics = entry.get("metrics").ok_or_else(|| {
                ConnectorError::parse(format!(
                    "LiteLLM /user/daily/activity: {name} on {date} has no metrics object"
                ))
            })?;
            let requests = metric_u64(metrics, "api_requests").ok_or_else(|| {
                ConnectorError::parse(format!(
                    "LiteLLM /user/daily/activity: {name} on {date} has no readable api_requests"
                ))
            })?;
            let tokens = metric_u64(metrics, "total_tokens").ok_or_else(|| {
                ConnectorError::parse(format!(
                    "LiteLLM /user/daily/activity: {name} on {date} has no readable total_tokens"
                ))
            })?;
            let slot = by_date.entry(date.clone()).or_insert((0, 0));
            slot.0 += requests;
            slot.1 += tokens;
        }
    }

    let has_more = match payload.get("metadata") {
        Some(meta) => {
            if let Some(flag) = meta.get("has_more").and_then(|v| v.as_bool()) {
                flag
            } else {
                let page = meta.get("page").and_then(|v| v.as_u64());
                let total = meta.get("total_pages").and_then(|v| v.as_u64());
                match (page, total) {
                    (Some(p), Some(t)) => p < t,
                    _ => false,
                }
            }
        }
        None => false,
    };

    let days = by_date
        .into_iter()
        .map(|(date, (requests, tokens))| DailyUsage {
            date,
            requests,
            tokens,
        })
        .collect();
    Ok(LitellmPage { days, has_more })
}
