//! Claude subscription usage.
//!
//! Endpoint (undocumented, may change):
//!   GET https://api.anthropic.com/api/oauth/usage
//!   Authorization: Bearer <OAuth token>
//!   anthropic-beta: oauth-2025-04-20
//!
//! Fields: five_hour / seven_day (and optionally seven_day_opus / seven_day_sonnet),
//! each with `utilization` and `resets_at`; optional `extra_usage`.
//!
//! Unit of `utilization`: a fraction 0..=1 (values <= 1 are scaled by 100, matching the
//! reference client). Values above 1 are treated as already being percentages.
//!
//! Login handling is not part of this slice: the connector reports "not connected".
//! The parser is implemented and tested against fixtures so a later slice only has to
//! add credential storage.

use chrono::{DateTime, Utc};
use lios_connector_sdk::{
    parse_rfc3339, ConnectionStatus, Connector, ConnectorError, ErrorKind, ProviderValues,
    UsageWindow, WindowScope,
};
use serde_json::Value;

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";

#[derive(Clone)]
pub struct ClaudeConnector;

impl ClaudeConnector {
    pub fn new() -> Self {
        Self
    }
}

impl Default for ClaudeConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Connector for ClaudeConnector {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn provider(&self) -> &'static str {
        "claude"
    }

    fn connection(&self) -> ConnectionStatus {
        ConnectionStatus::not_connected(
            "Claude login is not implemented in the server yet; no token is configured",
        )
    }

    async fn fetch(
        &self,
        _http: &reqwest::Client,
        _now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        Err(ConnectorError::new(
            ErrorKind::NotConfigured,
            None,
            "Claude login is not implemented in the server yet",
        ))
    }
}

/// Fetch path for a later slice, given an OAuth token. Not called by the server yet.
pub async fn fetch_with_token(
    http: &reqwest::Client,
    token: &str,
    _now: DateTime<Utc>,
) -> Result<ProviderValues, ConnectorError> {
    let payload = lios_connector_sdk::get_json(
        http,
        USAGE_URL,
        "Claude /api/oauth/usage",
        Some(token),
        &[("anthropic-beta", OAUTH_BETA_HEADER)],
    )
    .await?;
    parse_claude_usage(&payload)
}

fn utilization_percent(value: Option<&Value>) -> Option<f64> {
    let raw = value?.as_f64()?;
    if !raw.is_finite() || raw < 0.0 {
        return None;
    }
    let pct = if raw <= 1.0 { raw * 100.0 } else { raw };
    Some(pct.clamp(0.0, 100.0))
}

/// Parse a `/api/oauth/usage` response into normalized values.
pub fn parse_claude_usage(payload: &Value) -> Result<ProviderValues, ConnectorError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| ConnectorError::parse("Claude usage: response is not an object"))?;

    let mut values = ProviderValues {
        provider: "claude".to_string(),
        ..Default::default()
    };

    let windows: [(&str, &str, WindowScope); 4] = [
        ("five_hour", "Current session", WindowScope::Account),
        ("seven_day", "Current week", WindowScope::Account),
        ("seven_day_opus", "Opus week", WindowScope::Model),
        ("seven_day_sonnet", "Sonnet week", WindowScope::Model),
    ];

    for (key, label, scope) in windows {
        let Some(window) = obj.get(key).and_then(|w| w.as_object()) else {
            continue;
        };
        let Some(used_percent) = utilization_percent(window.get("utilization")) else {
            continue;
        };
        values.windows.push(UsageWindow {
            label: label.to_string(),
            used_percent: Some(used_percent),
            remaining_percent: Some((100.0 - used_percent).max(0.0)),
            resets_at: window.get("resets_at").and_then(parse_rfc3339),
            scope,
            ..Default::default()
        });
    }

    if let Some(extra) = obj.get("extra_usage").and_then(|e| e.as_object()) {
        let enabled = extra
            .get("is_enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if enabled {
            let used = extra.get("used_credits").and_then(|v| v.as_f64());
            let limit = extra.get("monthly_limit").and_then(|v| v.as_f64());
            let currency = extra
                .get("currency")
                .and_then(|v| v.as_str())
                .unwrap_or("USD")
                .to_ascii_lowercase();
            if let (Some(used), Some(limit)) = (used, limit) {
                values
                    .details
                    .push(format!("Extra usage: {used:.2} / {limit:.2} {currency}"));
                values.currency = Some(currency.clone());
                values.spend_this_month = Some(lios_connector_sdk::Money {
                    amount: used,
                    currency,
                });
            }
        }
    }

    if values.windows.is_empty() {
        return Err(ConnectorError::parse(
            "Claude usage: no known usage windows in response",
        ));
    }
    Ok(values)
}
