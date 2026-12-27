use std::time::Duration;

use chrono_tz::Tz;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints, MailEndpoint};

use crate::connectors::ConnectorDefaults;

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
    /// Connector settings changed in the app (env LIOS_SETTINGS_PATH).
    pub settings_path: String,
    pub connectors: ConnectorDefaults,
    pub mail: MailSettings,
}

pub struct ParsedEnv {
    pub config: Config,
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

        let settings_path = env_nonempty("LIOS_SETTINGS_PATH").unwrap_or_else(|| {
            std::path::Path::new(&db_path)
                .with_file_name("connector-settings.json")
                .to_string_lossy()
                .into_owned()
        });
        let claude_bin = env_nonempty("LIOS_CLAUDE_BIN")
            .unwrap_or_else(|| lios_connectors::claude::DEFAULT_BIN.to_string());
        let claude_config_dir = env_nonempty("LIOS_CLAUDE_CONFIG_DIR")
            .unwrap_or_else(|| DEFAULT_CLAUDE_CONFIG_DIR.to_string());
        let codex_auth_path = env_nonempty("LIOS_CODEX_AUTH_PATH")
            .unwrap_or_else(|| DEFAULT_CODEX_AUTH_PATH.to_string());
        let mut codex_endpoints = CodexEndpoints::default();
        if let Some(issuer) = env_nonempty("LIOS_CODEX_ISSUER") {
            codex_endpoints.issuer = issuer.trim_end_matches('/').to_string();
        }
        if let Some(usage_url) = env_nonempty("LIOS_CODEX_USAGE_URL") {
            codex_endpoints.usage_url = usage_url;
        }
        let connectors = ConnectorDefaults {
            openrouter_api_key: env_nonempty("OPENROUTER_API_KEY"),
            openrouter_management_key: env_nonempty("OPENROUTER_MANAGEMENT_KEY"),
            openrouter_base_url: env_nonempty("OPENROUTER_BASE_URL"),
            litellm_base_url: env_nonempty("LITELLM_BASE_URL"),
            litellm_api_key: env_nonempty("LITELLM_API_KEY"),
            claude: ClaudeConnector::new(ClaudeCli::new(claude_bin, claude_config_dir)),
            codex_store: CodexAuthStore::new(codex_auth_path),
            codex_endpoints,
        };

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
        Ok(ParsedEnv {
            config: Config {
                bind,
                db_path,
                app_token,
                snapshot_interval: Duration::from_secs(interval_secs),
                stale_after: Duration::from_secs(stale_after_secs),
                tz,
                settings_path,
                connectors,
                mail,
            },
        })
    }
}
