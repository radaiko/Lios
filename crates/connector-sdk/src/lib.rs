//! Connector contract for Lios.
//!
//! Connectors are first-party Rust code compiled into the server. A connector only
//! depends on this crate: it receives an HTTP client and the current time and returns
//! normalized values. It never touches the store, the API or credentials from disk.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Whether a connector has everything it needs to fetch right now.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Ready,
    NotConnected,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionStatus {
    pub state: ConnectionState,
    /// Human-readable reason (never contains a secret) when not connected.
    pub detail: Option<String>,
}

impl ConnectionStatus {
    pub fn ready() -> Self {
        Self {
            state: ConnectionState::Ready,
            detail: None,
        }
    }

    pub fn not_connected(detail: impl Into<String>) -> Self {
        Self {
            state: ConnectionState::NotConnected,
            detail: Some(detail.into()),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.state == ConnectionState::Ready
    }
}

/// Which allowance a window bounds: the whole login or one model family.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowScope {
    #[default]
    Account,
    Model,
}

/// One usage limit window (session, week, API key quota, ...).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct UsageWindow {
    pub label: String,
    /// Percentage used, 0..=100, when the provider reports a percentage/fraction.
    pub used_percent: Option<f64>,
    pub remaining_percent: Option<f64>,
    /// Absolute amounts when the provider reports them (e.g. an API key quota in USD).
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    /// Unit of `used`/`limit`/`remaining` (e.g. "usd"), if any.
    pub unit: Option<String>,
    /// Reset time if the provider reports an absolute time.
    pub resets_at: Option<DateTime<Utc>>,
    /// Reset description if the provider only reports a period (e.g. "daily").
    pub resets_text: Option<String>,
    #[serde(default)]
    pub scope: WindowScope,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Money {
    pub amount: f64,
    pub currency: String,
}

/// One day of traffic counters, used for history/recap (dates are the provider's own).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DailyUsage {
    /// `YYYY-MM-DD` in the provider's date calendar.
    pub date: String,
    pub requests: u64,
    pub tokens: u64,
}

/// Inclusive day range that a `daily` series fully covers (days without traffic are zero).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DailyWindow {
    /// First covered `YYYY-MM-DD`.
    pub from: String,
    /// Last covered `YYYY-MM-DD`.
    pub to: String,
}

/// Normalized values one connector fetch produces. This is what gets stored in the
/// append-only history and served to the app.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ProviderValues {
    pub provider: String,
    /// Subscription plan name when the provider reports one (e.g. Codex `plus`).
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
    /// Prepaid balance, when the provider has one.
    pub balance: Option<Money>,
    /// Provider-reported spend. Only present for providers that report money.
    pub spend_today: Option<Money>,
    pub spend_this_week: Option<Money>,
    pub spend_this_month: Option<Money>,
    /// Account lifetime total used; the server derives per-day/month spend by diffing
    /// this value between snapshots.
    pub total_usage: Option<f64>,
    pub total_credits: Option<f64>,
    pub currency: Option<String>,
    /// Per-day request/token counts (providers that report traffic instead of limits).
    #[serde(default)]
    pub daily: Vec<DailyUsage>,
    /// Day range fully covered by `daily` (every day in range is known, missing = zero).
    #[serde(default)]
    pub daily_window: Option<DailyWindow>,
    /// The provider has per-day traffic only with a management key that is missing or
    /// was rejected; the request counts must not be shown as zero.
    #[serde(default)]
    pub needs_management_key: bool,
    #[serde(default)]
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    Unauthorized,
    Forbidden,
    RateLimited,
    Http,
    Parse,
    Network,
    NotConfigured,
    /// The login was rejected or is missing; the source is not connected.
    NotConnected,
    Io,
}

impl ErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ErrorKind::Unauthorized => "unauthorized",
            ErrorKind::Forbidden => "forbidden",
            ErrorKind::RateLimited => "rate_limited",
            ErrorKind::Http => "http",
            ErrorKind::Parse => "parse",
            ErrorKind::Network => "network",
            ErrorKind::NotConfigured => "not_configured",
            ErrorKind::NotConnected => "not_connected",
            ErrorKind::Io => "io",
        }
    }
}

/// A failed fetch. The message is safe to show: no credentials, no response bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
}

impl ConnectorError {
    pub fn new(kind: ErrorKind, status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            kind,
            status,
            message: message.into(),
        }
    }

    pub fn http(status: u16, context: &str) -> Self {
        let kind = match status {
            401 => ErrorKind::Unauthorized,
            403 => ErrorKind::Forbidden,
            429 => ErrorKind::RateLimited,
            _ => ErrorKind::Http,
        };
        Self {
            kind,
            status: Some(status),
            message: format!("{context}: HTTP {status}"),
        }
    }

    pub fn parse(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Parse,
            status: None,
            message: message.into(),
        }
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Network,
            status: None,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.kind.as_str())
    }
}

impl std::error::Error for ConnectorError {}

/// Map a non-success HTTP response to a ConnectorError without reading the body.
pub fn http_status_error(context: &str, status: reqwest::StatusCode) -> ConnectorError {
    ConnectorError::http(status.as_u16(), context)
}

#[async_trait::async_trait]
pub trait Connector: Send + Sync {
    /// Stable connector id ("openrouter", "claude", "litellm-codex").
    fn id(&self) -> &'static str;
    /// Provider key used by the API and history ("openrouter", "claude", "codex").
    fn provider(&self) -> &'static str;
    /// Whether the connector can fetch right now.
    fn connection(&self) -> ConnectionStatus;
    /// Fetch the latest values. Must not write to any store.
    async fn fetch(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError>;

    /// Extra values to persist with a failed or not-connected attempt, for example
    /// traffic counts that have credentials of their own. The main success path uses
    /// `fetch`; this is only consulted when the provider's main values are unavailable.
    async fn fetch_supplementary(
        &self,
        _http: &reqwest::Client,
        _now: DateTime<Utc>,
    ) -> Option<ProviderValues> {
        None
    }
}

/// GET a JSON document, turning status codes and transport errors into ConnectorErrors.
pub async fn get_json(
    http: &reqwest::Client,
    url: &str,
    context: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Result<serde_json::Value, ConnectorError> {
    let mut req = http.get(url).header("Accept", "application/json");
    if let Some(token) = bearer {
        req = req.bearer_auth(token);
    }
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.map_err(|e| {
        // reqwest errors can carry the URL, never headers; keep only the class.
        ConnectorError::network(format!("{context}: request failed ({})", e.without_url()))
    })?;
    if !resp.status().is_success() {
        return Err(http_status_error(context, resp.status()));
    }
    resp.json::<serde_json::Value>()
        .await
        .map_err(|_| ConnectorError::parse(format!("{context}: response is not valid JSON")))
}

pub fn parse_rfc3339(value: &serde_json::Value) -> Option<DateTime<Utc>> {
    let text = value.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}
