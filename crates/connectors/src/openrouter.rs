//! OpenRouter usage via a normal API key.
//!
//! Sources:
//!   GET https://openrouter.ai/api/v1/credits -> data.total_credits, data.total_usage
//!   GET https://openrouter.ai/api/v1/key     -> data.limit, limit_remaining, limit_reset,
//!                                               usage, usage_daily/weekly/monthly (this key only)
//!
//! The account-wide spend per day/month is derived by the server from the difference of
//! `total_usage` between snapshots.

use chrono::{DateTime, Utc};
use lios_connector_sdk::{
    get_json, ConnectionStatus, Connector, ConnectorError, Money, ProviderValues, UsageWindow,
};
use serde_json::Value;

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Clone)]
pub struct OpenRouterConnector {
    api_key: Option<String>,
    base_url: String,
}

impl OpenRouterConnector {
    pub fn new(api_key: Option<String>, base_url: Option<String>) -> Self {
        let api_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let base_url = base_url
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        Self { api_key, base_url }
    }
}

#[async_trait::async_trait]
impl Connector for OpenRouterConnector {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn provider(&self) -> &'static str {
        "openrouter"
    }

    fn connection(&self) -> ConnectionStatus {
        match &self.api_key {
            Some(_) => ConnectionStatus::ready(),
            None => ConnectionStatus::not_connected("OPENROUTER_API_KEY is not set"),
        }
    }

    async fn fetch(
        &self,
        http: &reqwest::Client,
        _now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        let key = self.api_key.as_deref().ok_or_else(|| {
            ConnectorError::new(
                lios_connector_sdk::ErrorKind::NotConfigured,
                None,
                "OPENROUTER_API_KEY is not set",
            )
        })?;
        let credits_url = format!("{}/credits", self.base_url);
        let key_url = format!("{}/key", self.base_url);
        let credits = get_json(http, &credits_url, "OpenRouter /credits", Some(key), &[]).await?;
        let key_info = get_json(http, &key_url, "OpenRouter /key", Some(key), &[]).await?;
        parse_openrouter(&credits, &key_info)
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64())
}

/// Parse the two OpenRouter responses into normalized values.
pub fn parse_openrouter(
    credits: &Value,
    key_info: &Value,
) -> Result<ProviderValues, ConnectorError> {
    let credits_data = credits.get("data").unwrap_or(credits);
    let total_credits = num(credits_data.get("total_credits"));
    let total_usage = num(credits_data.get("total_usage"));
    if total_credits.is_none() && total_usage.is_none() {
        return Err(ConnectorError::parse(
            "OpenRouter /credits: missing total_credits/total_usage",
        ));
    }

    let key_data = key_info.get("data").unwrap_or(key_info);
    let mut values = ProviderValues {
        provider: "openrouter".to_string(),
        currency: Some("usd".to_string()),
        total_credits,
        total_usage,
        ..Default::default()
    };

    if let (Some(tc), Some(tu)) = (total_credits, total_usage) {
        values.balance = Some(Money {
            amount: tc - tu,
            currency: "usd".to_string(),
        });
        values
            .details
            .push(format!("Credits bought: ${tc:.2}, total used: ${tu:.2}"));
    }

    let limit = num(key_data.get("limit"));
    let limit_remaining = num(key_data.get("limit_remaining"));
    let limit_reset = key_data
        .get("limit_reset")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let (Some(limit), Some(remaining)) = (limit, limit_remaining) {
        if limit > 0.0 && remaining >= 0.0 && remaining <= limit {
            let used = limit - remaining;
            values.windows.push(UsageWindow {
                label: "API key limit".to_string(),
                used_percent: Some((used / limit) * 100.0),
                remaining_percent: Some((remaining / limit) * 100.0),
                used: Some(used),
                limit: Some(limit),
                remaining: Some(remaining),
                unit: Some("usd".to_string()),
                resets_at: None,
                resets_text: limit_reset.clone(),
                scope: Default::default(),
            });
        }
    }

    let usage = num(key_data.get("usage"));
    if let Some(usage) = usage {
        values
            .details
            .push(format!("API key usage all time: ${usage:.2}"));
    }
    let money = |key: &str| {
        num(key_data.get(key)).map(|amount| Money {
            amount,
            currency: "usd".to_string(),
        })
    };
    values.spend_today = money("usage_daily");
    values.spend_this_week = money("usage_weekly");
    values.spend_this_month = money("usage_monthly");

    Ok(values)
}
