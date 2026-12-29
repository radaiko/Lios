use std::time::Duration;

use chrono_tz::Tz;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};

use crate::connectors::{
    validate_instance, ConnectorDefaults, FeedDefault, InstanceDefault, DEFAULT_NEWS_FEEDS,
};
use crate::documents_judge::DEFAULT_PROMPT;
use crate::infra_config::InfraDefaults;

pub const DEFAULT_BIND: &str = "0.0.0.0:8080";
pub const DEFAULT_DB_PATH: &str = "/data/lios.db";
pub const DEFAULT_CODEX_AUTH_PATH: &str = "/data/codex-auth.json";
pub const DEFAULT_CLAUDE_CONFIG_DIR: &str = "/data/claude";
pub const DEFAULT_INTERVAL_SECS: u64 = 900;
pub const DEFAULT_STALE_AFTER_SECS: u64 = 1800;
pub const DEFAULT_TZ: &str = "UTC";
pub const DEFAULT_HA_SENSOR_STALE_SECS: u64 = 86_400;

#[derive(Clone)]
pub struct Config {
    pub bind: String,
    pub db_path: String,
    pub app_token: String,
    pub t3_upload_token: Option<String>,
    pub hermes_upload_token: Option<String>,
    /// LiteLLM key that may only read `GET /model/info` (env LIOS_LITELLM_PRICING_KEY).
    pub litellm_pricing_key: Option<String>,
    /// Machine name to LiteLLM key hash prefixes, unparsed (env LIOS_LITELLM_SPEND_KEYS).
    pub litellm_spend_keys: Option<String>,
    pub snapshot_interval: Duration,
    pub stale_after: Duration,
    /// Timezone for server-side day/month boundaries (env LIOS_TZ).
    pub tz: Tz,
    /// Connector settings changed in the app (env LIOS_SETTINGS_PATH).
    pub settings_path: String,
    /// A Home Assistant sensor not reported for longer than this is stale.
    pub ha_sensor_stale: Duration,
    pub connectors: ConnectorDefaults,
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

/// `LIOS_HA_INSTANCES` names the instances; `LIOS_HA_<NAME>_URL` and `_TOKEN` are each
/// one's defaults, `<NAME>` in capitals with '_' for spaces and '-'.
fn parse_ha_instances(
    names: Option<String>,
    var: impl Fn(&str) -> Option<String>,
) -> Result<Vec<InstanceDefault>, String> {
    let mut instances: Vec<InstanceDefault> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    for name in names.as_deref().unwrap_or("").split(',') {
        if name.trim().is_empty() {
            continue;
        }
        let name = validate_instance(name).map_err(|e| format!("LIOS_HA_INSTANCES: {e}"))?;
        let key = name.to_ascii_uppercase().replace([' ', '-'], "_");
        if keys.contains(&key) {
            return Err("LIOS_HA_INSTANCES names an instance twice".to_string());
        }
        instances.push(InstanceDefault {
            url: var(&format!("LIOS_HA_{key}_URL")),
            token: var(&format!("LIOS_HA_{key}_TOKEN")),
            name,
        });
        keys.push(key);
    }
    Ok(instances)
}

fn validate_upload_token(
    name: &str,
    app_token: &str,
    token: Option<String>,
) -> Result<Option<String>, String> {
    match token {
        None => Ok(None),
        Some(token) => {
            if token.len() < 16 {
                return Err(format!("{name} must be at least 16 characters"));
            }
            if token == app_token {
                return Err(format!("{name} must differ from LIOS_APP_TOKEN"));
            }
            Ok(Some(token))
        }
    }
}

impl Config {
    /// Build the configuration from the process environment.
    pub fn from_env() -> Result<ParsedEnv, String> {
        let app_token = env_nonempty("LIOS_APP_TOKEN")
            .ok_or_else(|| "LIOS_APP_TOKEN is required (bearer token the app sends)".to_string())?;
        if app_token.len() < 16 {
            return Err("LIOS_APP_TOKEN must be at least 16 characters".to_string());
        }
        let upload_token = |name: &str| validate_upload_token(name, &app_token, env_nonempty(name));
        let t3_upload_token = upload_token("LIOS_T3_UPLOAD_TOKEN")?;
        let hermes_upload_token = upload_token("LIOS_HERMES_UPLOAD_TOKEN")?;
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
            mail_url: env_nonempty("MAIL_MCP_URL"),
            mail_token: env_nonempty("MAIL_MCP_TOKEN"),
            mail_accounts: parse_mail_accounts(env_nonempty("LIOS_MAIL_ACCOUNTS")),
            ai_base_url: env_nonempty("LITELLM_BASE_URL"),
            ai_key: env_nonempty("LIOS_AI_KEY"),
            ai_model: env_nonempty("LIOS_AI_MODEL"),
            ha_instances: parse_ha_instances(env_nonempty("LIOS_HA_INSTANCES"), env_nonempty)?,
            caldav_url: env_nonempty("LIOS_CALDAV_URL"),
            caldav_username: env_nonempty("LIOS_CALDAV_USERNAME"),
            caldav_password: env_nonempty("LIOS_CALDAV_PASSWORD"),
            news_prompt: env_nonempty("LIOS_NEWS_PROMPT"),
            news_feeds: DEFAULT_NEWS_FEEDS
                .iter()
                .map(|(name, url)| FeedDefault {
                    name: name.to_string(),
                    url: url.to_string(),
                })
                .collect(),
            paperless_url: env_nonempty("PAPERLESS_MCP_URL"),
            paperless_token: env_nonempty("PAPERLESS_MCP_TOKEN"),
            paperless_web_url: env_nonempty("PAPERLESS_WEB_URL"),
            documents_prompt: env_nonempty("LIOS_DOCUMENTS_PROMPT")
                .or_else(|| Some(DEFAULT_PROMPT.to_string())),
            infra: InfraDefaults::from_env(env_nonempty)?,
        };
        let ha_sensor_stale_secs =
            env_u64("LIOS_HA_SENSOR_STALE_SECS", DEFAULT_HA_SENSOR_STALE_SECS)?;

        Ok(ParsedEnv {
            config: Config {
                bind,
                db_path,
                app_token,
                t3_upload_token,
                hermes_upload_token,
                litellm_pricing_key: env_nonempty("LIOS_LITELLM_PRICING_KEY"),
                litellm_spend_keys: env_nonempty("LIOS_LITELLM_SPEND_KEYS"),
                snapshot_interval: Duration::from_secs(interval_secs),
                stale_after: Duration::from_secs(stale_after_secs),
                tz,
                settings_path,
                ha_sensor_stale: Duration::from_secs(ha_sensor_stale_secs),
                connectors,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t3_upload_token_is_optional_but_must_be_long_and_distinct() {
        let app = "app-token-0123456789abcdef";
        assert_eq!(validate_upload_token("T", app, None).unwrap(), None);
        assert!(validate_upload_token("T", app, Some("short".to_string())).is_err());
        assert!(validate_upload_token("T", app, Some(app.to_string())).is_err());
        assert_eq!(
            validate_upload_token("T", app, Some("upload-token-0123456789".to_string())).unwrap(),
            Some("upload-token-0123456789".to_string())
        );
    }

    #[test]
    fn ha_instances_come_from_their_own_variables() {
        let var = |name: &str| match name {
            "LIOS_HA_NORTH_WING_URL" => Some("http://north.invalid".to_string()),
            "LIOS_HA_SOUTH_TOKEN" => Some("south-token".to_string()),
            _ => None,
        };
        let instances = parse_ha_instances(Some("North wing, south,".to_string()), var).unwrap();
        assert_eq!(instances.len(), 2);
        assert_eq!(instances[0].url.as_deref(), Some("http://north.invalid"));
        assert_eq!(instances[0].token, None);
        assert_eq!(instances[1].token.as_deref(), Some("south-token"));
        assert!(parse_ha_instances(Some("a-b,A_B".to_string()), var).is_err());
        assert!(parse_ha_instances(Some("x/y".to_string()), var).is_err());
    }
}
