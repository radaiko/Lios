//! The connector registry: server environment defaults plus the settings changed in
//! the app (on/off and credentials).
//!
//! App settings live in their own file (mode 0600), never in the history database, and
//! secret values are never returned by the API or logged.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lios_connector_sdk::Connector;
use lios_connectors::{
    ClaudeConnector, CodexAuthStore, CodexConnector, CodexEndpoints, LiteLlmCodexConnector,
    OpenRouterConnector,
};
use serde::{Deserialize, Serialize};

const MAX_VALUE_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Write-only: the API reports whether it is set, never the value.
    Secret,
    Url,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::Secret => "secret",
            FieldKind::Url => "url",
        }
    }
}

pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
}

pub struct Descriptor {
    pub id: &'static str,
    pub name: &'static str,
    /// The area of the app it feeds; the settings page groups by this.
    pub group: &'static str,
    /// Whether it has a login of its own to connect and disconnect.
    pub login: bool,
    pub fields: &'static [Field],
}

/// Apple Health is read on the phone and uploaded, so the server never fetches it.
pub const APPLE_HEALTH: &str = "apple_health";
/// LiteLLM adds traffic counts to the Codex history; it has no snapshots of its own.
pub const LITELLM: &str = "litellm";

/// Every connector the app can configure, whatever it feeds. For the fetched ones the id
/// is also the history provider key.
pub const CONNECTORS: [Descriptor; 5] = [
    Descriptor {
        id: "openrouter",
        name: "OpenRouter",
        group: "AI usage",
        login: false,
        fields: &[
            Field {
                key: "api_key",
                label: "API key",
                kind: FieldKind::Secret,
            },
            Field {
                key: "management_key",
                label: "Management key (request counts)",
                kind: FieldKind::Secret,
            },
        ],
    },
    Descriptor {
        id: "claude",
        name: "Claude",
        group: "AI usage",
        login: true,
        fields: &[],
    },
    Descriptor {
        id: "codex",
        name: "Codex",
        group: "AI usage",
        login: true,
        fields: &[],
    },
    Descriptor {
        id: LITELLM,
        name: "LiteLLM (Codex traffic)",
        group: "AI usage",
        login: false,
        fields: &[
            Field {
                key: "base_url",
                label: "URL",
                kind: FieldKind::Url,
            },
            Field {
                key: "api_key",
                label: "API key",
                kind: FieldKind::Secret,
            },
        ],
    },
    Descriptor {
        id: APPLE_HEALTH,
        name: "Apple Health",
        group: "Health",
        login: false,
        fields: &[],
    },
];

pub fn descriptor(id: &str) -> Option<&'static Descriptor> {
    CONNECTORS.iter().find(|c| c.id == id)
}

/// What the server was started with.
#[derive(Clone)]
pub struct ConnectorDefaults {
    pub openrouter_api_key: Option<String>,
    pub openrouter_management_key: Option<String>,
    pub openrouter_base_url: Option<String>,
    pub litellm_base_url: Option<String>,
    pub litellm_api_key: Option<String>,
    pub claude: ClaudeConnector,
    pub codex_store: CodexAuthStore,
    pub codex_endpoints: CodexEndpoints,
}

impl ConnectorDefaults {
    fn value(&self, id: &str, key: &str) -> Option<&str> {
        match (id, key) {
            ("openrouter", "api_key") => self.openrouter_api_key.as_deref(),
            ("openrouter", "management_key") => self.openrouter_management_key.as_deref(),
            ("litellm", "base_url") => self.litellm_base_url.as_deref(),
            ("litellm", "api_key") => self.litellm_api_key.as_deref(),
            _ => None,
        }
    }
}

// No Debug: the values include secrets.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    enabled: bool,
    values: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            values: BTreeMap::new(),
        }
    }
}

/// A change from the app. A `None` value removes the app's override.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub enabled: Option<bool>,
    #[serde(default)]
    pub values: BTreeMap<String, Option<String>>,
}

#[derive(Debug)]
pub enum UpdateError {
    Invalid(String),
    Save(std::io::Error),
}

/// Where a field's effective value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    App,
    Server,
    Unset,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::App => "app",
            Source::Server => "server",
            Source::Unset => "unset",
        }
    }
}

pub struct Registry {
    path: PathBuf,
    defaults: ConnectorDefaults,
    settings: Mutex<BTreeMap<String, Settings>>,
}

impl Registry {
    /// Load the saved settings. A missing file means "server defaults, all enabled"; an
    /// unreadable one is an error, so a disabled connector is never silently re-enabled.
    pub fn load(path: impl Into<PathBuf>, defaults: ConnectorDefaults) -> Result<Self, String> {
        let path = path.into();
        let settings = match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|e| {
                // Only the position: the message could quote a secret value.
                format!(
                    "{} is not valid connector settings (line {}, column {})",
                    path.display(),
                    e.line(),
                    e.column()
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(Self {
            path,
            defaults,
            settings: Mutex::new(settings),
        })
    }

    fn settings(&self, id: &str) -> Settings {
        let all = self.settings.lock().expect("settings mutex poisoned");
        all.get(id).cloned().unwrap_or_default()
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        self.settings(id).enabled
    }

    /// The effective value of a field and where it comes from.
    pub fn value(&self, id: &str, key: &str) -> (Option<String>, Source) {
        effective(&self.defaults, &self.settings(id), id, key)
    }

    pub fn defaults(&self) -> &ConnectorDefaults {
        &self.defaults
    }

    /// The connector as currently configured, or `None` when it is off or unknown.
    pub fn build(&self, id: &str) -> Option<Arc<dyn Connector>> {
        let settings = self.settings(id);
        if !settings.enabled {
            return None;
        }
        let value = |key| effective(&self.defaults, &settings, id, key).0;
        match id {
            "openrouter" => Some(Arc::new(OpenRouterConnector::new(
                value("api_key"),
                value("management_key"),
                self.defaults.openrouter_base_url.clone(),
            ))),
            "claude" => Some(Arc::new(self.defaults.claude.clone())),
            "codex" => {
                let litellm = self.litellm();
                Some(Arc::new(CodexConnector::with_endpoints(
                    self.defaults.codex_store.clone(),
                    litellm,
                    self.defaults.codex_endpoints.clone(),
                )))
            }
            _ => None,
        }
    }

    /// LiteLLM as currently configured, or `None` when it is off or incomplete.
    pub fn litellm(&self) -> Option<LiteLlmCodexConnector> {
        let settings = self.settings(LITELLM);
        let value = |key| effective(&self.defaults, &settings, LITELLM, key).0;
        let litellm = LiteLlmCodexConnector::new(value("base_url"), value("api_key"));
        (settings.enabled && litellm.connection().is_ready()).then_some(litellm)
    }

    /// All enabled connectors.
    pub fn active(&self) -> Vec<Arc<dyn Connector>> {
        CONNECTORS.iter().filter_map(|c| self.build(c.id)).collect()
    }

    /// Validate and save a change. Nothing is applied when any part of it is invalid.
    pub fn update(&self, connector: &Descriptor, change: Change) -> Result<(), UpdateError> {
        let mut all = self.settings.lock().expect("settings mutex poisoned");
        let mut next = all.clone();
        let entry = next.entry(connector.id.to_string()).or_default();
        if let Some(enabled) = change.enabled {
            entry.enabled = enabled;
        }
        for (key, value) in change.values {
            let field = connector
                .fields
                .iter()
                .find(|f| f.key == key)
                .ok_or_else(|| UpdateError::Invalid(format!("unknown setting: {key}")))?;
            match value {
                None => {
                    entry.values.remove(&key);
                }
                Some(value) => {
                    let value = validate(field, &value).map_err(UpdateError::Invalid)?;
                    entry.values.insert(key, value);
                }
            }
        }
        // The server's key must not be sent to an address chosen in the app.
        if connector.id == LITELLM {
            let source = |key| effective(&self.defaults, entry, connector.id, key).1;
            if source("base_url") == Source::App && source("api_key") == Source::Server {
                return Err(UpdateError::Invalid(
                    "enter the LiteLLM API key together with a new LiteLLM URL".to_string(),
                ));
            }
        }
        self.save(&next).map_err(UpdateError::Save)?;
        *all = next;
        Ok(())
    }

    /// Atomic replace with mode 0600. Callers hold the settings lock.
    fn save(&self, settings: &BTreeMap<String, Settings>) -> std::io::Result<()> {
        let data = serde_json::to_vec(settings)?;
        let tmp = self.path.with_extension("json.tmp");
        match std::fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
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
        std::fs::rename(&tmp, &self.path)
    }
}

fn effective(
    defaults: &ConnectorDefaults,
    settings: &Settings,
    id: &str,
    key: &str,
) -> (Option<String>, Source) {
    if let Some(value) = settings.values.get(key) {
        return (Some(value.clone()), Source::App);
    }
    match defaults.value(id, key) {
        Some(value) => (Some(value.to_string()), Source::Server),
        None => (None, Source::Unset),
    }
}

/// Error messages name the field, never the value.
fn validate(field: &Field, value: &str) -> Result<String, String> {
    let value = value.trim();
    let label = field.label;
    if value.is_empty() || value.len() > MAX_VALUE_LEN || value.chars().any(char::is_control) {
        return Err(format!("{label} must be a single non-empty line"));
    }
    if field.kind == FieldKind::Url {
        let url = reqwest::Url::parse(value).ok().filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        });
        if url.is_none() {
            return Err(format!(
                "{label} must be an http(s) address without a user or password"
            ));
        }
    }
    Ok(value.to_string())
}
