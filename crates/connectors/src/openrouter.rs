//! OpenRouter usage via a normal API key, plus request counts via a management key.
//!
//! Sources:
//!   GET https://openrouter.ai/api/v1/credits  -> data.total_credits, data.total_usage
//!   GET https://openrouter.ai/api/v1/key      -> data.limit, limit_remaining, limit_reset,
//!                                               usage, usage_daily (this key only)
//!   GET https://openrouter.ai/api/v1/activity -> data[] rows (date, model, endpoint_id,
//!                                               requests, prompt_tokens, completion_tokens,
//!                                               usage) for the last 30 completed UTC days
//!
//! The activity endpoint needs a management key (`OPENROUTER_MANAGEMENT_KEY`). Without it,
//! or when it answers 401/403, the other OpenRouter values are still returned and
//! `needs_management_key` is set so the app shows "needs management key" instead of 0.
//!
//! The account-wide spend per day is derived by the server from the difference of
//! `total_usage` between snapshots.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use lios_connector_sdk::{
    get_json, ConnectionStatus, Connector, ConnectorError, DailyUsage, DailyWindow, ErrorKind,
    Money, ProviderValues, UsageWindow,
};
use serde_json::Value;

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Clone)]
pub struct OpenRouterConnector {
    api_key: Option<String>,
    management_key: Option<String>,
    base_url: String,
}

impl OpenRouterConnector {
    pub fn new(
        api_key: Option<String>,
        management_key: Option<String>,
        base_url: Option<String>,
    ) -> Self {
        let cleanup =
            |key: Option<String>| key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        let api_key = cleanup(api_key);
        let management_key = cleanup(management_key);
        let base_url = base_url
            .map(|b| b.trim().trim_end_matches('/').to_string())
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        Self {
            api_key,
            management_key,
            base_url,
        }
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
        now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        let key = self.api_key.as_deref().ok_or_else(|| {
            ConnectorError::new(
                ErrorKind::NotConfigured,
                None,
                "OPENROUTER_API_KEY is not set",
            )
        })?;
        let credits_url = format!("{}/credits", self.base_url);
        let key_url = format!("{}/key", self.base_url);
        let credits = get_json(http, &credits_url, "OpenRouter /credits", Some(key), &[]).await?;
        let key_info = get_json(http, &key_url, "OpenRouter /key", Some(key), &[]).await?;
        let mut values = parse_openrouter(&credits, &key_info)?;

        let Some(management_key) = self.management_key.as_deref() else {
            values.needs_management_key = true;
            return Ok(values);
        };
        let activity_url = format!("{}/activity", self.base_url);
        match get_json(
            http,
            &activity_url,
            "OpenRouter /activity",
            Some(management_key),
            &[],
        )
        .await
        {
            Ok(activity) => match parse_openrouter_activity(&activity) {
                Ok(daily) => {
                    values.daily = daily;
                    values.daily_window = Some(completed_utc_window(now));
                }
                Err(e) => values
                    .details
                    .push(format!("Activity unavailable: {}", e.message)),
            },
            Err(e) if matches!(e.kind, ErrorKind::Forbidden | ErrorKind::Unauthorized) => {
                values.needs_management_key = true;
            }
            Err(e) => values
                .details
                .push(format!("Activity unavailable: {}", e.message)),
        }
        Ok(values)
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64())
}

/// Parse the credits and key responses into normalized values.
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
    values.spend_today = num(key_data.get("usage_daily")).map(|amount| Money {
        amount,
        currency: "usd".to_string(),
    });

    Ok(values)
}

/// Sum `/activity` rows per UTC day, sorted by date.
pub fn parse_openrouter_activity(payload: &Value) -> Result<Vec<DailyUsage>, ConnectorError> {
    let rows = payload
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| payload.as_array())
        .ok_or_else(|| ConnectorError::parse("OpenRouter /activity: missing data array"))?;

    let mut per_day: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let date = row
            .get("date")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ConnectorError::parse(format!("OpenRouter /activity: row {index} has no date"))
            })?;
        if NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err() {
            return Err(ConnectorError::parse(format!(
                "OpenRouter /activity: row {index} has invalid date {date:?}"
            )));
        }
        let requests = row.get("requests").and_then(whole_number).ok_or_else(|| {
            ConnectorError::parse(format!(
                "OpenRouter /activity: row {index} has no readable requests"
            ))
        })?;
        let prompt = row.get("prompt_tokens").and_then(whole_number).unwrap_or(0);
        let completion = row
            .get("completion_tokens")
            .and_then(whole_number)
            .unwrap_or(0);
        let entry = per_day.entry(date.to_string()).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(requests);
        entry.1 = entry.1.saturating_add(prompt.saturating_add(completion));
    }

    Ok(per_day
        .into_iter()
        .map(|(date, (requests, tokens))| DailyUsage {
            date,
            requests,
            tokens,
        })
        .collect())
}

fn whole_number(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let n = value.as_f64()?;
    if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= u64::MAX as f64 {
        Some(n as u64)
    } else {
        None
    }
}

/// The 30 completed UTC days before `now` (today is not included).
pub fn completed_utc_window(now: DateTime<Utc>) -> DailyWindow {
    let today = now.date_naive();
    let to = today - chrono::Duration::days(1);
    let from = today - chrono::Duration::days(30);
    DailyWindow {
        from: from.format("%Y-%m-%d").to_string(),
        to: to.format("%Y-%m-%d").to_string(),
    }
}
