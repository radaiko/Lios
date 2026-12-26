//! Codex subscription usage through Lios' own ChatGPT login.
//!
//! Login is the OpenAI device-code flow:
//!   1. POST {issuer}/api/accounts/deviceauth/usercode  {"client_id": ...}
//!   2. The user opens {issuer}/codex/device and enters the returned user code.
//!   3. POST {issuer}/api/accounts/deviceauth/token     {"device_auth_id", "user_code"}
//!      (403/404 mean the user has not approved yet; 200 returns an authorization code)
//!   4. POST {issuer}/oauth/token (grant_type=authorization_code) -> access/refresh tokens
//!
//! Usage:
//!   GET https://chatgpt.com/backend-api/wham/usage
//!   Authorization: Bearer <access token>, plus the account id / residency headers taken
//!   from the access token's JWT claims.
//! Fields: `rate_limit.primary_window` / `secondary_window` (`used_percent`, `reset_at`,
//! `limit_window_seconds`) and `plan_type`.
//!
//! Tokens live in their own file (mode 0600), never in the history database, and are never
//! logged or returned by the API. Refresh tokens rotate: a refreshed token is written with
//! an atomic replace so a crash cannot leave a half-written file.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use lios_connector_sdk::{
    parse_rfc3339, ConnectionStatus, Connector, ConnectorError, ErrorKind, ProviderValues,
    UsageWindow, WindowScope,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::litellm_codex::LiteLlmCodexConnector;

pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const DEFAULT_ISSUER: &str = "https://auth.openai.com";
pub const DEFAULT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub const REFRESH_SKEW_SECONDS: i64 = 120;
pub const DEVICE_FLOW_TIMEOUT_SECONDS: u64 = 15 * 60;

/// Endpoints of the Codex login and usage APIs (overridable for tests).
#[derive(Debug, Clone)]
pub struct CodexEndpoints {
    pub issuer: String,
    pub usage_url: String,
    pub client_id: String,
}

impl Default for CodexEndpoints {
    fn default() -> Self {
        Self {
            issuer: DEFAULT_ISSUER.to_string(),
            usage_url: DEFAULT_USAGE_URL.to_string(),
            client_id: CODEX_CLIENT_ID.to_string(),
        }
    }
}

impl CodexEndpoints {
    pub fn verification_url(&self) -> String {
        format!("{}/codex/device", self.issuer.trim_end_matches('/'))
    }
    fn usercode_url(&self) -> String {
        format!(
            "{}/api/accounts/deviceauth/usercode",
            self.issuer.trim_end_matches('/')
        )
    }
    fn device_token_url(&self) -> String {
        format!(
            "{}/api/accounts/deviceauth/token",
            self.issuer.trim_end_matches('/')
        )
    }
    fn oauth_token_url(&self) -> String {
        format!("{}/oauth/token", self.issuer.trim_end_matches('/'))
    }
    fn device_callback_url(&self) -> String {
        format!("{}/deviceauth/callback", self.issuer.trim_end_matches('/'))
    }
}

/// OAuth tokens for Lios' own Codex login. Never derive Debug: it would print secrets.
#[derive(Clone, Serialize, Deserialize)]
pub struct CodexTokens {
    access_token: String,
    refresh_token: String,
}

impl CodexTokens {
    pub fn new(access_token: impl Into<String>, refresh_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into().trim().to_string(),
            refresh_token: refresh_token.into().trim().to_string(),
        }
    }
    fn is_complete(&self) -> bool {
        !self.access_token.is_empty() && !self.refresh_token.is_empty()
    }
}

impl fmt::Debug for CodexTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CodexTokens { access_token: <redacted>, refresh_token: <redacted> }")
    }
}

/// File-backed token store (`0600`, atomic replacement).
#[derive(Clone)]
pub struct CodexAuthStore {
    path: Arc<PathBuf>,
    lock: Arc<Mutex<()>>,
}

impl CodexAuthStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Arc::new(path.into()),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether a complete token pair is stored. Reads only the non-secret structure.
    pub fn has_tokens(&self) -> bool {
        read_tokens(&self.path).is_some()
    }

    pub async fn save_tokens(&self, tokens: &CodexTokens) -> Result<(), ConnectorError> {
        let _guard = self.lock.lock().await;
        write_tokens_atomic(&self.path, tokens)
    }

    pub async fn clear_tokens(&self) {
        let _guard = self.lock.lock().await;
        let _ = std::fs::remove_file(&*self.path);
    }
}

fn read_tokens(path: &Path) -> Option<CodexTokens> {
    let data = std::fs::read(path).ok()?;
    let tokens: CodexTokens = serde_json::from_slice(&data).ok()?;
    if tokens.is_complete() {
        Some(tokens)
    } else {
        None
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn write_tokens_atomic(path: &Path, tokens: &CodexTokens) -> Result<(), ConnectorError> {
    if !tokens.is_complete() {
        return Err(ConnectorError::new(
            ErrorKind::NotConfigured,
            None,
            "Codex token file cannot be saved without both tokens",
        ));
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|e| {
            ConnectorError::new(
                ErrorKind::Io,
                None,
                format!("Codex token directory could not be created: {e}"),
            )
        })?;
    }
    let data = serde_json::to_vec(tokens).map_err(|_| {
        ConnectorError::new(ErrorKind::Io, None, "Codex token file could not be encoded")
    })?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("codex-auth.json");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = match parent {
        Some(parent) => parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id())),
        None => PathBuf::from(format!(".{file_name}.tmp.{}.{seq}", std::process::id())),
    };
    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(ConnectorError::new(
            ErrorKind::Io,
            None,
            format!("Codex token file could not be saved: {e}"),
        ));
    }
    Ok(())
}

/// One device-code login request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    pub device_auth_id: String,
    pub user_code: String,
    pub verification_url: String,
    pub interval_seconds: u64,
    pub expires_in_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    Pending,
    Authorized {
        authorization_code: String,
        code_verifier: String,
    },
}

fn value_u64(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    if let Some(s) = value.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    let f = value.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
        Some(f as u64)
    } else {
        None
    }
}

fn network_error(context: &str, err: reqwest::Error) -> ConnectorError {
    ConnectorError::network(format!("{context}: request failed ({})", err.without_url()))
}

async fn post_json(
    http: &reqwest::Client,
    url: &str,
    context: &str,
    body: &Value,
) -> Result<reqwest::Response, ConnectorError> {
    http.post(url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", "lios-server/0.1")
        .json(body)
        .send()
        .await
        .map_err(|e| network_error(context, e))
}

/// Step 1 of the device-code login: ask for a user code.
pub async fn request_device_code(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
) -> Result<DeviceCode, ConnectorError> {
    let response = post_json(
        http,
        &endpoints.usercode_url(),
        "Codex device login",
        &serde_json::json!({ "client_id": endpoints.client_id }),
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(ConnectorError::http(status.as_u16(), "Codex device login"));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|_| ConnectorError::parse("Codex device login: response is not valid JSON"))?;
    let device_auth_id = payload
        .get("device_auth_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ConnectorError::parse("Codex device login: missing device_auth_id"))?
        .to_string();
    let user_code = payload
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ConnectorError::parse("Codex device login: missing user_code"))?
        .to_string();
    let interval_seconds = payload
        .get("interval")
        .and_then(value_u64)
        .unwrap_or(5)
        .max(3);
    let expires_in_seconds = payload
        .get("expires_in")
        .and_then(value_u64)
        .filter(|s| *s > 0)
        .unwrap_or(DEVICE_FLOW_TIMEOUT_SECONDS)
        .clamp(60, DEVICE_FLOW_TIMEOUT_SECONDS);
    Ok(DeviceCode {
        device_auth_id,
        user_code,
        verification_url: endpoints.verification_url(),
        interval_seconds,
        expires_in_seconds,
    })
}

/// Step 3: poll until the user approved the code in the browser (403/404 = pending).
pub async fn poll_device_authorization(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
    device_auth_id: &str,
    user_code: &str,
) -> Result<DevicePoll, ConnectorError> {
    let response = post_json(
        http,
        &endpoints.device_token_url(),
        "Codex device login polling",
        &serde_json::json!({ "device_auth_id": device_auth_id, "user_code": user_code }),
    )
    .await?;
    let status = response.status();
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND {
        return Ok(DevicePoll::Pending);
    }
    if !status.is_success() {
        return Err(ConnectorError::http(
            status.as_u16(),
            "Codex device login polling",
        ));
    }
    let payload: Value = response.json().await.map_err(|_| {
        ConnectorError::parse("Codex device login polling: response is not valid JSON")
    })?;
    let authorization_code = payload
        .get("authorization_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ConnectorError::parse("Codex device login: response missing authorization_code")
        })?
        .to_string();
    let code_verifier = payload
        .get("code_verifier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ConnectorError::parse("Codex device login: response missing code_verifier"))?
        .to_string();
    Ok(DevicePoll::Authorized {
        authorization_code,
        code_verifier,
    })
}

fn tokens_from_payload(
    payload: &Value,
    context: &str,
    fallback_refresh: Option<&str>,
) -> Result<CodexTokens, ConnectorError> {
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ConnectorError::parse(format!("{context}: response missing access_token"))
        })?;
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(fallback_refresh)
        .ok_or_else(|| {
            ConnectorError::parse(format!("{context}: response missing refresh_token"))
        })?;
    Ok(CodexTokens::new(access_token, refresh_token))
}

async fn post_oauth_form(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
    context: &str,
    form: &[(&str, &str)],
) -> Result<reqwest::Response, ConnectorError> {
    http.post(endpoints.oauth_token_url())
        .header("Accept", "application/json")
        .header("User-Agent", "lios-server/0.1")
        .form(form)
        .send()
        .await
        .map_err(|e| network_error(context, e))
}

/// Step 4: exchange the approved authorization code for tokens.
pub async fn exchange_device_code(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
    authorization_code: &str,
    code_verifier: &str,
) -> Result<CodexTokens, ConnectorError> {
    let redirect_uri = endpoints.device_callback_url();
    let form = [
        ("grant_type", "authorization_code"),
        ("code", authorization_code),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", endpoints.client_id.as_str()),
        ("code_verifier", code_verifier),
    ];
    let response = post_oauth_form(http, endpoints, "Codex token exchange", &form).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(ConnectorError::http(
            status.as_u16(),
            "Codex token exchange",
        ));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|_| ConnectorError::parse("Codex token exchange: response is not valid JSON"))?;
    tokens_from_payload(&payload, "Codex token exchange", None)
}

/// Refresh the access token. A rejected refresh token is reported as `Unauthorized` so the
/// caller can drop the stored login; transient errors keep the stored tokens.
async fn refresh_oauth_tokens(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
    current: &CodexTokens,
) -> Result<CodexTokens, ConnectorError> {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", current.refresh_token.as_str()),
        ("client_id", endpoints.client_id.as_str()),
    ];
    let response = post_oauth_form(http, endpoints, "Codex token refresh", &form).await?;
    let status = response.status();
    if status == reqwest::StatusCode::BAD_REQUEST
        || status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
    {
        return Err(ConnectorError::new(
            ErrorKind::Unauthorized,
            Some(status.as_u16()),
            format!(
                "Codex token refresh was rejected (HTTP {})",
                status.as_u16()
            ),
        ));
    }
    if !status.is_success() {
        return Err(ConnectorError::http(status.as_u16(), "Codex token refresh"));
    }
    let payload: Value = response
        .json()
        .await
        .map_err(|_| ConnectorError::parse("Codex token refresh: response is not valid JSON"))?;
    tokens_from_payload(
        &payload,
        "Codex token refresh",
        Some(&current.refresh_token),
    )
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn access_token_expiring(token: &str, now: DateTime<Utc>) -> bool {
    let Some(claims) = decode_jwt_claims(token) else {
        return false;
    };
    let Some(exp) = claims.get("exp").and_then(Value::as_f64) else {
        return false;
    };
    (exp as i64) <= now.timestamp() + REFRESH_SKEW_SECONDS
}

fn account_headers(token: &str) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let Some(claims) = decode_jwt_claims(token) else {
        return headers;
    };
    let Some(auth) = claims
        .get("https://api.openai.com/auth")
        .and_then(Value::as_object)
    else {
        return headers;
    };
    if let Some(account_id) = auth
        .get("chatgpt_account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        headers.push(("ChatGPT-Account-ID".to_string(), account_id.to_string()));
    }
    let residency = auth
        .get("chatgpt_data_residency")
        .and_then(Value::as_str)
        .or_else(|| {
            auth.get("chatgpt_compute_residency")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(residency) = residency {
        headers.push((
            "x-openai-internal-codex-residency".to_string(),
            residency.to_string(),
        ));
    }
    headers
}

async fn get_usage(
    http: &reqwest::Client,
    endpoints: &CodexEndpoints,
    token: &str,
) -> Result<Value, ConnectorError> {
    let mut request = http
        .get(&endpoints.usage_url)
        .header("Accept", "application/json")
        .header("User-Agent", "codex-cli")
        .bearer_auth(token);
    for (name, value) in account_headers(token) {
        request = request.header(name, value);
    }
    let response = request
        .send()
        .await
        .map_err(|e| network_error("Codex /backend-api/wham/usage", e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(ConnectorError::http(
            status.as_u16(),
            "Codex /backend-api/wham/usage",
        ));
    }
    response.json::<Value>().await.map_err(|_| {
        ConnectorError::parse("Codex /backend-api/wham/usage: response is not valid JSON")
    })
}

fn not_connected_error(detail: &str) -> ConnectorError {
    ConnectorError::new(ErrorKind::NotConnected, None, detail)
}

/// Codex subscription usage, with optional LiteLLM per-day traffic counts for history.
#[derive(Clone)]
pub struct CodexConnector {
    store: CodexAuthStore,
    litellm: Option<LiteLlmCodexConnector>,
    endpoints: CodexEndpoints,
}

impl CodexConnector {
    pub fn new(store: CodexAuthStore, litellm: Option<LiteLlmCodexConnector>) -> Self {
        Self {
            store,
            litellm,
            endpoints: CodexEndpoints::default(),
        }
    }

    pub fn with_endpoints(
        store: CodexAuthStore,
        litellm: Option<LiteLlmCodexConnector>,
        endpoints: CodexEndpoints,
    ) -> Self {
        Self {
            store,
            litellm,
            endpoints,
        }
    }

    pub fn store(&self) -> CodexAuthStore {
        self.store.clone()
    }

    pub fn endpoints(&self) -> CodexEndpoints {
        self.endpoints.clone()
    }

    /// Fetch LiteLLM traffic counts when they are configured, regardless of the Codex login.
    async fn fetch_traffic(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<Option<ProviderValues>, ConnectorError> {
        let Some(litellm) = &self.litellm else {
            return Ok(None);
        };
        if !litellm.connection().is_ready() {
            return Ok(None);
        }
        litellm.fetch(http, now).await.map(Some)
    }
}

#[async_trait::async_trait]
impl Connector for CodexConnector {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn provider(&self) -> &'static str {
        "codex"
    }

    fn connection(&self) -> ConnectionStatus {
        if self.store.has_tokens() {
            ConnectionStatus::ready()
        } else {
            ConnectionStatus::not_connected("Codex is not connected")
        }
    }

    async fn fetch(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        let tokens = {
            let _guard = self.store.lock.lock().await;
            let Some(mut tokens) = read_tokens(&self.store.path) else {
                return Err(not_connected_error("Codex is not connected"));
            };
            if access_token_expiring(&tokens.access_token, now) {
                match refresh_oauth_tokens(http, &self.endpoints, &tokens).await {
                    Ok(updated) => {
                        write_tokens_atomic(&self.store.path, &updated)?;
                        tokens = updated;
                    }
                    Err(e) if e.kind == ErrorKind::Unauthorized => {
                        let _ = std::fs::remove_file(&*self.store.path);
                        return Err(not_connected_error(
                            "Codex login was rejected; connect Codex again",
                        ));
                    }
                    Err(e) => return Err(e),
                }
            }
            tokens
        };

        let payload = match get_usage(http, &self.endpoints, &tokens.access_token).await {
            Ok(payload) => payload,
            Err(e) if e.kind == ErrorKind::Unauthorized => {
                let refreshed = {
                    let _guard = self.store.lock.lock().await;
                    let Some(current) = read_tokens(&self.store.path) else {
                        return Err(not_connected_error("Codex is not connected"));
                    };
                    if current.access_token != tokens.access_token {
                        // Another request already rotated the pair.
                        current
                    } else {
                        match refresh_oauth_tokens(http, &self.endpoints, &current).await {
                            Ok(updated) => {
                                write_tokens_atomic(&self.store.path, &updated)?;
                                updated
                            }
                            Err(refresh_err) if refresh_err.kind == ErrorKind::Unauthorized => {
                                let _ = std::fs::remove_file(&*self.store.path);
                                return Err(not_connected_error(
                                    "Codex login was rejected; connect Codex again",
                                ));
                            }
                            Err(refresh_err) => return Err(refresh_err),
                        }
                    }
                };
                match get_usage(http, &self.endpoints, &refreshed.access_token).await {
                    Ok(payload) => payload,
                    Err(retry_err) if retry_err.kind == ErrorKind::Unauthorized => {
                        self.store.clear_tokens().await;
                        return Err(not_connected_error(
                            "Codex login was rejected; connect Codex again",
                        ));
                    }
                    Err(retry_err) => return Err(retry_err),
                }
            }
            Err(e) => return Err(e),
        };

        let mut values = parse_codex_usage(&payload)?;
        match self.fetch_traffic(http, now).await {
            Ok(Some(traffic)) => {
                // Recorded in history only; the app does not show request/token counts.
                values.daily = traffic.daily;
                values.daily_window = traffic.daily_window;
            }
            Ok(None) => {}
            Err(e) => values
                .details
                .push(format!("Traffic counts unavailable: {}", e.message)),
        }
        Ok(values)
    }

    async fn fetch_supplementary(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Option<ProviderValues> {
        self.fetch_traffic(http, now).await.ok().flatten()
    }
}

fn parse_reset(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::Number(number) => {
            let seconds = number.as_f64()?;
            if !seconds.is_finite() {
                return None;
            }
            DateTime::from_timestamp(seconds.trunc() as i64, 0)
        }
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            if let Some(parsed) = parse_rfc3339(value) {
                return Some(parsed);
            }
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|naive| Utc.from_utc_datetime(&naive))
        }
        _ => None,
    }
}

fn title_case_slug(raw: &str) -> String {
    raw.split(['_', '-', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut out = String::new();
            for c in part.chars() {
                if out.is_empty() {
                    out.extend(c.to_uppercase());
                } else {
                    out.extend(c.to_lowercase());
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn window_label(window: &Value, fallback: &str) -> String {
    match window.get("limit_window_seconds").and_then(value_u64) {
        Some(18_000) => "5-hour".to_string(),
        Some(604_800) => "Weekly".to_string(),
        _ => fallback.to_string(),
    }
}

/// Parse a `/backend-api/wham/usage` response into normalized values.
///
/// A response without any readable window is a parse error, never a fabricated 0%/100%.
pub fn parse_codex_usage(payload: &Value) -> Result<ProviderValues, ConnectorError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| ConnectorError::parse("Codex usage: response is not an object"))?;
    let rate_limit = obj
        .get("rate_limit")
        .and_then(Value::as_object)
        .ok_or_else(|| ConnectorError::parse("Codex usage: missing rate_limit object"))?;

    let mut windows = Vec::new();
    for (key, fallback) in [("primary_window", "5-hour"), ("secondary_window", "Weekly")] {
        let Some(window) = rate_limit.get(key).and_then(Value::as_object) else {
            continue;
        };
        let used_percent = window
            .get("used_percent")
            .and_then(Value::as_f64)
            .ok_or_else(|| {
                ConnectorError::parse(format!("Codex usage: {key} has no readable used_percent"))
            })?;
        if !used_percent.is_finite() || used_percent < 0.0 {
            return Err(ConnectorError::parse(format!(
                "Codex usage: {key} has an invalid used_percent"
            )));
        }
        let used_percent = used_percent.clamp(0.0, 100.0);
        let value = Value::Object(window.clone());
        windows.push(UsageWindow {
            label: window_label(&value, fallback),
            used_percent: Some(used_percent),
            remaining_percent: Some((100.0 - used_percent).max(0.0)),
            resets_at: window.get("reset_at").and_then(parse_reset),
            scope: WindowScope::Account,
            ..Default::default()
        });
    }
    if windows.is_empty() {
        return Err(ConnectorError::parse(
            "Codex usage: no known usage windows in response",
        ));
    }

    let plan = obj
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(title_case_slug);

    Ok(ProviderValues {
        provider: "codex".to_string(),
        plan,
        windows,
        ..Default::default()
    })
}
