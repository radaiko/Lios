//! Codex traffic via the LiteLLM proxy.
//!
//! Endpoint the connector key must be allowed to read:
//!   GET {LITELLM_BASE_URL}/user/daily/activity?start_date=YYYY-MM-DD&end_date=YYYY-MM-DD
//!
//! The response lists per-day request and token counts, broken down by model. Only
//! traffic routed through LiteLLM is visible; this connector counts models under
//! `chatgpt/*`. LiteLLM reports no plan limits (limit percentages are out of scope).

use chrono::{DateTime, Duration, Utc};
use lios_connector_sdk::{
    get_json, ConnectionStatus, Connector, ConnectorError, ErrorKind, ProviderValues,
};
use serde_json::Value;

const ACTIVITY_PATH: &str = "/user/daily/activity";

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
        let start = today - Duration::days(6);
        let url = format!(
            "{base_url}{ACTIVITY_PATH}?start_date={}&end_date={}",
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
        parse_litellm_activity(&payload, today)
    }
}

fn model_requests(model: &Value) -> u64 {
    ["requests", "api_requests"]
        .iter()
        .find_map(|k| model.get(*k).and_then(|v| v.as_u64()))
        .unwrap_or(0)
}

fn model_tokens(model: &Value) -> u64 {
    ["tokens", "total_tokens"]
        .iter()
        .find_map(|k| model.get(*k).and_then(|v| v.as_u64()))
        .unwrap_or(0)
}

/// Parse a `/user/daily/activity` response. `today` is the UTC day treated as "today".
pub fn parse_litellm_activity(
    payload: &Value,
    today: chrono::NaiveDate,
) -> Result<ProviderValues, ConnectorError> {
    let results = payload
        .get("results")
        .and_then(|r| r.as_array())
        .or_else(|| payload.as_array())
        .ok_or_else(|| {
            ConnectorError::parse("LiteLLM /user/daily/activity: missing results array")
        })?;

    let today_text = today.format("%Y-%m-%d").to_string();
    let mut requests_today = 0u64;
    let mut tokens_today = 0u64;
    let mut requests_7d = 0u64;
    let mut tokens_7d = 0u64;
    let mut spend_7d = 0.0f64;
    let mut models_seen = 0usize;

    for row in results {
        let date = row.get("date").and_then(|d| d.as_str()).unwrap_or("");
        let Some(models) = row
            .get("breakdown")
            .and_then(|b| b.get("models"))
            .and_then(|m| m.as_object())
        else {
            continue;
        };
        let mut row_requests = 0u64;
        let mut row_tokens = 0u64;
        let mut row_spend = 0.0f64;
        for (name, model) in models {
            if !name.starts_with("chatgpt/") {
                continue;
            }
            models_seen += 1;
            row_requests += model_requests(model);
            row_tokens += model_tokens(model);
            row_spend += model.get("spend").and_then(|v| v.as_f64()).unwrap_or(0.0);
        }
        requests_7d += row_requests;
        tokens_7d += row_tokens;
        spend_7d += row_spend;
        if date == today_text {
            requests_today += row_requests;
            tokens_today += row_tokens;
        }
    }

    let mut details = vec![
        "Counts chatgpt/* traffic routed through LiteLLM only".to_string(),
        format!("Models seen in range: {models_seen}"),
    ];
    if spend_7d > 0.0 {
        details.push(format!("LiteLLM spend 7d: ${spend_7d:.2}"));
    }

    Ok(ProviderValues {
        provider: "codex".to_string(),
        requests_today: Some(requests_today),
        tokens_today: Some(tokens_today),
        requests_7d: Some(requests_7d),
        tokens_7d: Some(tokens_7d),
        details,
        ..Default::default()
    })
}
