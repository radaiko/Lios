use std::time::Duration;

use chrono_tz::Tz;
use lios_connector_sdk::Connector;
use lios_connectors::{
    ClaudeCli, ClaudeConnector, CodexAuthStore, CodexConnector, CodexEndpoints,
    LiteLlmCodexConnector, MailEndpoint, OpenRouterConnector,
};

use crate::mail::MailSettings;
use crate::mail_classify::Classifier;

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_DB_PATH: &str = "/data/lios.db";
pub const DEFAULT_CODEX_AUTH_PATH: &str = "/data/codex-auth.json";
pub const DEFAULT_CLAUDE_CONFIG_DIR: &str = "/data/claude";
pub const DEFAULT_INTERVAL_SECS: u64 = 900;
pub const DEFAULT_STALE_AFTER_SECS: u64 = 1800;
pub const DEFAULT_TZ: &str = "UTC";

#[derive(Clone)]
pub struct Config {
    pub bind: String,
    pub db_path: String,
    pub app_token: String,
    pub snapshot_interval: Duration,
    pub stale_after: Duration,
    /// Timezone for server-side day/month boundaries (env LIOS_TZ).
    pub tz: Tz,
    pub openrouter: OpenRouterConnector,
    pub claude: ClaudeConnector,
    pub codex: CodexConnector,
    pub codex_endpoints: CodexEndpoints,
    pub mail: MailSettings,
}

pub struct ParsedEnv {
    pub config: Config,
    pub warnings: Vec<String>,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match env_nonempty(name) {
        None => Ok(default),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("{name} must be a positive integer, got {raw:?}")),
    }
}

/// Comma-separated account names; blanks and repeats are dropped.
fn parse_mail_accounts(raw: Option<String>) -> Vec<String> {
    let mut accounts: Vec<String> = Vec::new();
    for name in raw.as_deref().unwrap_or("").split(',') {
        let name = name.trim();
        if !name.is_empty() && !accounts.iter().any(|a| a == name) {
            accounts.push(name.to_string());
        }
    }
    accounts
}

impl Config {
    /// Build the configuration from the process environment.
    pub fn from_env() -> Result<ParsedEnv, String> {
        let app_token = env_nonempty("LIOS_APP_TOKEN")
            .ok_or_else(|| "LIOS_APP_TOKEN is required (bearer token the app sends)".to_string())?;
        if app_token.len() < 16 {
            return Err("LIOS_APP_TOKEN must be at least 16 characters".to_string());
        }
        let bind = env_nonempty("LIOS_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let db_path = env_nonempty("LIOS_DB_PATH").unwrap_or_else(|| DEFAULT_DB_PATH.to_string());
        let interval_secs = env_u64("LIOS_SNAPSHOT_INTERVAL_SECS", DEFAULT_INTERVAL_SECS)?;
        if interval_secs == 0 {
            return Err("LIOS_SNAPSHOT_INTERVAL_SECS must be at least 1".to_string());
        }
        let stale_after_secs = env_u64("LIOS_STALE_AFTER_SECS", DEFAULT_STALE_AFTER_SECS)?;
        if stale_after_secs == 0 {
            return Err("LIOS_STALE_AFTER_SECS must be at least 1".to_string());
        }

        let tz_raw = env_nonempty("LIOS_TZ").unwrap_or_else(|| DEFAULT_TZ.to_string());
        let tz: Tz = tz_raw.parse().map_err(|_| {
            format!("LIOS_TZ must be an IANA timezone name like Europe/Vienna, got {tz_raw:?}")
        })?;

        let mut warnings = Vec::new();
        let openrouter = OpenRouterConnector::new(
            env_nonempty("OPENROUTER_API_KEY"),
            env_nonempty("OPENROUTER_MANAGEMENT_KEY"),
            env_nonempty("OPENROUTER_BASE_URL"),
        );
        let claude_bin = env_nonempty("LIOS_CLAUDE_BIN")
            .unwrap_or_else(|| lios_connectors::claude::DEFAULT_BIN.to_string());
        let claude_config_dir = env_nonempty("LIOS_CLAUDE_CONFIG_DIR")
            .unwrap_or_else(|| DEFAULT_CLAUDE_CONFIG_DIR.to_string());
        let claude = ClaudeConnector::new(ClaudeCli::new(claude_bin, claude_config_dir));
        let codex_auth_path = env_nonempty("LIOS_CODEX_AUTH_PATH")
            .unwrap_or_else(|| DEFAULT_CODEX_AUTH_PATH.to_string());
        let codex_store = CodexAuthStore::new(codex_auth_path);
        let litellm = LiteLlmCodexConnector::new(
            env_nonempty("LITELLM_BASE_URL"),
            env_nonempty("LITELLM_API_KEY"),
        );
        let litellm = if litellm.connection().is_ready() {
            Some(litellm)
        } else {
            None
        };
        let mut codex_endpoints = CodexEndpoints::default();
        if let Some(issuer) = env_nonempty("LIOS_CODEX_ISSUER") {
            codex_endpoints.issuer = issuer.trim_end_matches('/').to_string();
        }
        if let Some(usage_url) = env_nonempty("LIOS_CODEX_USAGE_URL") {
            codex_endpoints.usage_url = usage_url;
        }
        let codex = CodexConnector::with_endpoints(codex_store, litellm, codex_endpoints.clone());
        if !openrouter.connection().is_ready() {
            warnings.push(
                "OpenRouter connector not connected: OPENROUTER_API_KEY is not set".to_string(),
            );
        } else if env_nonempty("OPENROUTER_MANAGEMENT_KEY").is_none() {
            warnings.push(
                "OpenRouter request counts need OPENROUTER_MANAGEMENT_KEY (activity endpoint)"
                    .to_string(),
            );
        }
        if !claude.connection().is_ready() {
            warnings.push(
                "Claude connector not connected: Claude Code is not installed (LIOS_CLAUDE_BIN)"
                    .to_string(),
            );
        }
        if !codex.connection().is_ready() {
            warnings.push(
                "Codex connector not connected: start the Codex connect flow from the app"
                    .to_string(),
            );
        }

        let mail = MailSettings {
            accounts: parse_mail_accounts(env_nonempty("LIOS_MAIL_ACCOUNTS")),
            endpoint: MailEndpoint::new(
                env_nonempty("MAIL_MCP_URL"),
                env_nonempty("MAIL_MCP_TOKEN"),
            ),
            classifier: Classifier::new(
                env_nonempty("LITELLM_BASE_URL"),
                env_nonempty("LIOS_AI_KEY"),
                env_nonempty("LIOS_AI_MODEL"),
            ),
        };
        if !mail.accounts.is_empty() {
            if mail.endpoint.is_none() {
                warnings.push(
                    "Mail not connected: MAIL_MCP_URL / MAIL_MCP_TOKEN is not set".to_string(),
                );
            }
            if mail.classifier.is_none() {
                warnings.push(
                    "Mail stays unclassified: LITELLM_BASE_URL / LIOS_AI_KEY is not set"
                        .to_string(),
                );
            }
        }

        Ok(ParsedEnv {
            config: Config {
                bind,
                db_path,
                app_token,
                snapshot_interval: Duration::from_secs(interval_secs),
                stale_after: Duration::from_secs(stale_after_secs),
                tz,
                openrouter,
                claude,
                codex,
                codex_endpoints,
                mail,
            },
            warnings,
        })
    }
}
