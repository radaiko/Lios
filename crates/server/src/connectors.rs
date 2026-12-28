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
use lios_connectors::caldav::CalDavEndpoint;
use lios_connectors::ha::{self, HaEndpoint};
use lios_connectors::infra::checks::Expected;
use lios_connectors::paperless::PaperlessEndpoint;
use lios_connectors::{
    ClaudeConnector, CodexAuthStore, CodexConnector, CodexEndpoints, LiteLlmCodexConnector,
    MailEndpoint, OpenRouterConnector,
};
use serde::{Deserialize, Serialize};

use crate::documents::DocumentSettings;
use crate::documents_judge::Judge;
use crate::infra_config::{
    InfraDefaults, CHECKS, CHECK_FIELDS, K3S, K3S_FIELDS, PBS, PBS_FIELDS, PROXMOX, PROXMOX_FIELDS,
    TRUENAS, TRUENAS_FIELDS,
};
use crate::mail::MailSettings;
use crate::mail_classify::{Classifier, DEFAULT_MODEL};
use crate::news::NewsSettings;
use crate::news_rank::Ranker;

const MAX_VALUE_LEN: usize = 4096;
const MAX_ACCOUNT_LEN: usize = 128;
const MAX_ACCOUNTS: usize = 50;
const MAX_INSTANCES: usize = 10;
const MAX_CHECKS: usize = 50;
const MAX_INSTANCE_LEN: usize = 32;
const MAX_ENTITIES: usize = 20;
const MAX_PROMPT_CHARS: usize = 8000;
const MAX_FEEDS: usize = 40;
const MAX_MODELS: usize = 10;
/// The settings entry that holds the local models; not a connector.
const MODELS: &str = "models";
/// The model the server environment configures, used until another is chosen.
pub const DEFAULT_MODEL_ENTRY: &str = "default";
/// What a local model is configured with.
const MODEL_FIELDS: [Field; 2] = [
    Field {
        key: "model",
        label: "Model name",
        kind: FieldKind::Text,
    },
    Field {
        key: "key",
        label: "Model key",
        kind: FieldKind::Secret,
    },
];
const MAX_WORDS: usize = 20;
const MAX_WORD_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Write-only: the API reports whether it is set, never the value.
    Secret,
    Url,
    Text,
    /// Free text over several lines; empty is a value of its own.
    Multiline,
    /// The name of one of the local models.
    Model,
    /// A whole number from 1 to `max`.
    Number {
        max: u32,
    },
    /// "true" or "false".
    Switch,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::Secret => "secret",
            FieldKind::Url => "url",
            FieldKind::Text => "text",
            FieldKind::Multiline => "multiline",
            FieldKind::Model => "model",
            FieldKind::Number { .. } => "number",
            FieldKind::Switch => "switch",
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
/// Mail is synced per account by its own service, not as a usage source.
pub const MAIL: &str = "mail";
/// Home Assistant is read per instance by its own service and feeds Car and Solar.
pub const HOME_ASSISTANT: &str = "homeassistant";
/// The iPhone's calendars, uploaded by the app.
pub const CALENDAR_IPHONE: &str = "calendar_iphone";
/// Read by the calendar service.
pub const CALENDAR_CALDAV: &str = "calendar_caldav";
/// News feeds are read by their own service.
pub const NEWS: &str = "news";
/// Documents are read by their own service.
pub const DOCUMENTS: &str = "documents";

/// The feeds News starts with: public ones, to be changed in the app.
pub const DEFAULT_NEWS_FEEDS: [(&str, &str); 5] = [
    ("OpenAI", "https://openai.com/news/rss.xml"),
    ("Google DeepMind", "https://deepmind.google/blog/rss.xml"),
    (
        "Google AI",
        "https://blog.google/innovation-and-ai/technology/ai/rss/",
    ),
    ("Hugging Face", "https://huggingface.co/blog/feed.xml"),
    (
        "Simon Willison",
        "https://simonwillison.net/atom/everything/",
    ),
];

/// Every connector the app can configure, whatever it feeds. For the fetched ones the id
/// is also the history provider key.
pub const CONNECTORS: [Descriptor; 16] = [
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
    Descriptor {
        id: HOME_ASSISTANT,
        name: "Home Assistant",
        group: "Car and Solar",
        login: false,
        // Per instance: see `INSTANCE_FIELDS`.
        fields: &[],
    },
    Descriptor {
        id: MAIL,
        name: "Mail",
        group: "Mail",
        login: false,
        fields: &[
            Field {
                key: "url",
                label: "Mail server URL",
                kind: FieldKind::Url,
            },
            Field {
                key: "token",
                label: "Mail server token",
                kind: FieldKind::Secret,
            },
            Field {
                key: "model",
                label: "Local model",
                kind: FieldKind::Model,
            },
        ],
    },
    Descriptor {
        id: CALENDAR_IPHONE,
        name: "iPhone calendars",
        group: "Calendar",
        login: false,
        fields: &[],
    },
    Descriptor {
        id: CALENDAR_CALDAV,
        name: "CalDAV",
        group: "Calendar",
        login: false,
        fields: &[
            Field {
                key: "url",
                label: "CalDAV server URL",
                kind: FieldKind::Url,
            },
            Field {
                key: "username",
                label: "User name",
                kind: FieldKind::Text,
            },
            Field {
                key: "password",
                label: "App password",
                kind: FieldKind::Secret,
            },
        ],
    },
    Descriptor {
        id: NEWS,
        name: "News",
        group: "News",
        login: false,
        fields: &[
            Field {
                key: "prompt",
                label: "Prefilter prompt",
                kind: FieldKind::Multiline,
            },
            Field {
                key: "model",
                label: "Local model",
                kind: FieldKind::Model,
            },
        ],
    },
    Descriptor {
        id: DOCUMENTS,
        name: "Documents",
        group: "Documents",
        login: false,
        fields: &[
            Field {
                key: "url",
                label: "Paperless MCP URL",
                kind: FieldKind::Url,
            },
            Field {
                key: "token",
                label: "Paperless MCP token",
                kind: FieldKind::Secret,
            },
            Field {
                key: "web_url",
                label: "Paperless web address (for links)",
                kind: FieldKind::Url,
            },
            Field {
                key: "prompt",
                label: "What needs action",
                kind: FieldKind::Multiline,
            },
            Field {
                key: "model",
                label: "Local model",
                kind: FieldKind::Model,
            },
        ],
    },
    Descriptor {
        id: CHECKS,
        name: "Service checks",
        group: "Infrastructure",
        login: false,
        fields: &[],
    },
    Descriptor {
        id: PROXMOX,
        name: "Proxmox VE",
        group: "Infrastructure",
        login: false,
        fields: PROXMOX_FIELDS,
    },
    Descriptor {
        id: PBS,
        name: "Proxmox Backup Server",
        group: "Infrastructure",
        login: false,
        fields: PBS_FIELDS,
    },
    Descriptor {
        id: K3S,
        name: "Kubernetes (k3s)",
        group: "Infrastructure",
        login: false,
        fields: K3S_FIELDS,
    },
    Descriptor {
        id: TRUENAS,
        name: "TrueNAS",
        group: "Infrastructure",
        login: false,
        fields: TRUENAS_FIELDS,
    },
];

/// What every Home Assistant instance is configured with.
pub const INSTANCE_FIELDS: [Field; 2] = [
    Field {
        key: "url",
        label: "Home Assistant URL",
        kind: FieldKind::Url,
    },
    Field {
        key: "token",
        label: "Long-lived access token",
        kind: FieldKind::Secret,
    },
];

/// An instance named by the server environment, with its defaults.
#[derive(Clone)]
pub struct InstanceDefault {
    pub name: String,
    pub url: Option<String>,
    pub token: Option<String>,
}

/// One local model behind LiteLLM. No `Debug`: it holds the key.
#[derive(Clone)]
pub struct ModelEntry {
    pub name: String,
    pub model: (String, Source),
    pub key: (Option<String>, Source),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ModelSetting {
    values: BTreeMap<String, String>,
}

/// A change to one local model: `model` and `key`; `null` removes the app's value.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelChange {
    pub values: BTreeMap<String, Option<String>>,
}

/// A feed of the server's default list.
#[derive(Clone)]
pub struct FeedDefault {
    pub name: String,
    pub url: String,
}

/// One configured feed. Its address identifies it.
#[derive(Clone)]
pub struct NewsFeed {
    pub url: String,
    pub name: String,
    /// Only items with one of these words, when there are any.
    pub include: Vec<String>,
    /// No item with one of these words.
    pub exclude: Vec<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct FeedSetting {
    /// Hides a feed of the default list.
    removed: bool,
    name: Option<String>,
    include: Vec<String>,
    exclude: Vec<String>,
}

/// A change to one feed from the app; what is left out stays.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeedChange {
    pub name: Option<String>,
    pub include: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
}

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
    pub mail_url: Option<String>,
    pub mail_token: Option<String>,
    /// `LIOS_MAIL_ACCOUNTS`, in order.
    pub mail_accounts: Vec<String>,
    /// Where the local models are. Server environment only, on purpose: mail text and
    /// the model keys must not follow an address entered in the app.
    pub ai_base_url: Option<String>,
    /// The default local model and its key.
    pub ai_key: Option<String>,
    pub ai_model: Option<String>,
    /// `LIOS_HA_INSTANCES`, in order.
    pub ha_instances: Vec<InstanceDefault>,
    pub caldav_url: Option<String>,
    pub caldav_username: Option<String>,
    pub caldav_password: Option<String>,
    pub news_prompt: Option<String>,
    pub news_feeds: Vec<FeedDefault>,
    pub paperless_url: Option<String>,
    pub paperless_token: Option<String>,
    pub paperless_web_url: Option<String>,
    /// What needs action; the server's own or the built-in one.
    pub documents_prompt: Option<String>,
    pub infra: InfraDefaults,
}

impl ConnectorDefaults {
    fn value(&self, id: &str, key: &str) -> Option<&str> {
        match (id, key) {
            ("openrouter", "api_key") => self.openrouter_api_key.as_deref(),
            ("openrouter", "management_key") => self.openrouter_management_key.as_deref(),
            ("litellm", "base_url") => self.litellm_base_url.as_deref(),
            ("litellm", "api_key") => self.litellm_api_key.as_deref(),
            ("mail", "url") => self.mail_url.as_deref(),
            ("mail", "token") => self.mail_token.as_deref(),
            ("news", "prompt") => self.news_prompt.as_deref(),
            ("documents", "url") => self.paperless_url.as_deref(),
            ("documents", "token") => self.paperless_token.as_deref(),
            ("documents", "web_url") => self.paperless_web_url.as_deref(),
            ("documents", "prompt") => self.documents_prompt.as_deref(),
            ("calendar_caldav", "url") => self.caldav_url.as_deref(),
            ("calendar_caldav", "username") => self.caldav_username.as_deref(),
            ("calendar_caldav", "password") => self.caldav_password.as_deref(),
            _ => self
                .infra
                .values
                .iter()
                .find(|((i, k), _)| *i == id && *k == key)
                .map(|(_, v)| v.as_str()),
        }
    }
}

// No Debug: the values include secrets.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    enabled: bool,
    values: BTreeMap<String, String>,
    /// Mail accounts changed in the app, on top of the server's list.
    accounts: BTreeMap<String, AccountSetting>,
    /// Home Assistant instances changed or added in the app.
    instances: BTreeMap<String, InstanceSetting>,
    /// News feeds changed or added in the app, by address.
    feeds: BTreeMap<String, FeedSetting>,
    /// Local models changed or added in the app (only in the `models` entry).
    models: BTreeMap<String, ModelSetting>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct InstanceSetting {
    enabled: bool,
    /// Hides an instance the server configuration names.
    removed: bool,
    values: BTreeMap<String, String>,
    roles: ha::Mapping,
}

impl Default for InstanceSetting {
    fn default() -> Self {
        Self {
            enabled: true,
            removed: false,
            values: BTreeMap::new(),
            roles: ha::Mapping::new(),
        }
    }
}

/// One configured Home Assistant instance. No `Debug`: it holds the token.
#[derive(Clone)]
pub struct Instance {
    pub name: String,
    pub enabled: bool,
    /// Named by the server configuration, or added in the app.
    pub source: Source,
    pub url: (Option<String>, Source),
    pub token: (Option<String>, Source),
    pub roles: ha::Mapping,
}

impl Instance {
    /// `None` when something is missing, or a server token would go to an address
    /// chosen in the app.
    pub fn endpoint(&self) -> Option<HaEndpoint> {
        if self.url.1 == Source::App && self.token.1 == Source::Server {
            return None;
        }
        HaEndpoint::new(self.url.0.clone(), self.token.0.clone())
    }
}

/// One configured service check.
pub struct CheckEntry {
    pub name: String,
    pub enabled: bool,
    pub source: Source,
    values: Vec<(&'static str, Option<String>, Source)>,
}

impl CheckEntry {
    pub fn value(&self, key: &str) -> (Option<&str>, Source) {
        self.values
            .iter()
            .find(|(k, ..)| *k == key)
            .map_or((None, Source::Unset), |(_, v, from)| (v.as_deref(), *from))
    }
}

/// A change to one instance from the app.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstanceChange {
    pub enabled: Option<bool>,
    /// `url` and `token`; `null` removes the app's value.
    pub values: BTreeMap<String, Option<String>>,
    /// Role -> entity ids; an empty list unsets the role.
    pub roles: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AccountSetting {
    On,
    Off,
    /// Hides an account the server configuration names.
    Removed,
}

/// One configured mail account.
pub struct AccountEntry {
    pub name: String,
    pub enabled: bool,
    pub source: Source,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            values: BTreeMap::new(),
            accounts: BTreeMap::new(),
            instances: BTreeMap::new(),
            feeds: BTreeMap::new(),
            models: BTreeMap::new(),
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
    /// Mail only: `true` adds or switches on, `false` switches off, `null` removes.
    #[serde(default)]
    pub accounts: BTreeMap<String, Option<bool>>,
    /// Home Assistant instances and service checks: an object adds or changes one,
    /// `null` removes it.
    #[serde(default)]
    pub instances: BTreeMap<String, Option<InstanceChange>>,
    /// News only, by address: an object adds or changes a feed, `null` removes it.
    #[serde(default)]
    pub feeds: BTreeMap<String, Option<FeedChange>>,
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
        let mut settings: BTreeMap<String, Settings> = match std::fs::read(&path) {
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
        move_mail_model(&mut settings);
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

    /// The server's accounts in their order, then those added in the app.
    pub fn mail_accounts(&self) -> Vec<AccountEntry> {
        let changed = self.settings(MAIL).accounts;
        let server = &self.defaults.mail_accounts;
        let added = changed.keys().filter(|name| !server.contains(name));
        server
            .iter()
            .chain(added)
            .filter_map(|name| {
                let setting = changed.get(name);
                (setting != Some(&AccountSetting::Removed)).then(|| AccountEntry {
                    name: name.clone(),
                    enabled: setting != Some(&AccountSetting::Off),
                    source: if server.contains(name) {
                        Source::Server
                    } else {
                        Source::App
                    },
                })
            })
            .collect()
    }

    /// Mail as currently configured. No accounts when mail is switched off.
    pub fn mail(&self) -> MailSettings {
        let settings = self.settings(MAIL);
        let value = |key| effective(&self.defaults, &settings, MAIL, key).0;
        let accounts = if settings.enabled {
            self.mail_accounts()
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.name)
                .collect()
        } else {
            Vec::new()
        };
        let model = self.selected_model(MAIL);
        MailSettings {
            accounts,
            endpoint: MailEndpoint::new(value("url"), value("token")),
            classifier: model.and_then(|m| {
                Classifier::new(self.defaults.ai_base_url.clone(), m.key.0, Some(m.model.0))
            }),
        }
    }

    /// `None` when CalDAV is off or incomplete, or a server password would go to an
    /// address chosen in the app.
    pub fn caldav(&self) -> Option<CalDavEndpoint> {
        let settings = self.settings(CALENDAR_CALDAV);
        let value = |key| effective(&self.defaults, &settings, CALENDAR_CALDAV, key);
        let ((url, url_from), (password, password_from)) = (value("url"), value("password"));
        if !settings.enabled || (url_from == Source::App && password_from == Source::Server) {
            return None;
        }
        CalDavEndpoint::new(url, value("username").0, password)
    }

    /// The default model, then those added in the app.
    pub fn models(&self) -> Vec<ModelEntry> {
        models_from(&self.defaults, &self.settings(MODELS))
    }

    /// The name of the model a connector uses.
    pub fn model_choice(&self, id: &str) -> String {
        self.value(id, "model")
            .0
            .unwrap_or_else(|| DEFAULT_MODEL_ENTRY.to_string())
    }

    /// `None` when the chosen model is gone.
    pub fn selected_model(&self, id: &str) -> Option<ModelEntry> {
        let name = self.model_choice(id);
        self.models().into_iter().find(|m| m.name == name)
    }

    /// The connectors that use a local model and have chosen this one.
    pub fn model_users(&self, name: &str) -> Vec<&'static str> {
        CONNECTORS
            .iter()
            .filter(|c| c.fields.iter().any(|f| f.kind == FieldKind::Model))
            .filter(|c| self.model_choice(c.id) == name)
            .map(|c| c.name)
            .collect()
    }

    /// Add or change a local model, or with `None` remove it. For the default one that
    /// only removes what was entered in the app.
    pub fn update_model(&self, name: &str, change: Option<ModelChange>) -> Result<(), UpdateError> {
        let name = validate_instance(name).map_err(|_| {
            UpdateError::Invalid(
                "a model is named with up to 32 letters, digits, spaces, '-' or '_'".to_string(),
            )
        })?;
        if change.is_none() && name != DEFAULT_MODEL_ENTRY {
            let users = self.model_users(&name);
            if !users.is_empty() {
                return Err(UpdateError::Invalid(format!(
                    "in use by {}; choose another model there first",
                    users.join(" and ")
                )));
            }
        }
        let mut all = self.settings.lock().expect("settings mutex poisoned");
        let mut next = all.clone();
        let entry = next.entry(MODELS.to_string()).or_default();
        match change {
            None => {
                entry.models.remove(&name);
            }
            Some(change) => {
                let model = entry.models.entry(name).or_default();
                for (key, value) in change.values {
                    let field = MODEL_FIELDS
                        .iter()
                        .find(|f| f.key == key)
                        .ok_or_else(|| UpdateError::Invalid(format!("unknown setting: {key}")))?;
                    match value {
                        None => {
                            model.values.remove(&key);
                        }
                        Some(value) => {
                            let value = validate(field, &value).map_err(UpdateError::Invalid)?;
                            model.values.insert(key, value);
                        }
                    }
                }
                if entry.models.len() > MAX_MODELS {
                    return Err(UpdateError::Invalid("too many models".to_string()));
                }
            }
        }
        self.save(&next).map_err(UpdateError::Save)?;
        *all = next;
        Ok(())
    }

    /// The default feeds in their order, then those added in the app. Whether News as a
    /// whole is on is `is_enabled(NEWS)`.
    pub fn news_feeds(&self) -> Vec<NewsFeed> {
        let changed = self.settings(NEWS).feeds;
        let defaults = &self.defaults.news_feeds;
        let added = changed
            .keys()
            .filter(|url| !defaults.iter().any(|d| d.url == **url));
        defaults
            .iter()
            .map(|d| (&d.url, Some(&d.name)))
            .chain(added.map(|url| (url, None)))
            .filter_map(|(url, default_name)| {
                let setting = changed.get(url).cloned().unwrap_or_default();
                (!setting.removed).then(|| NewsFeed {
                    url: url.clone(),
                    name: setting
                        .name
                        .or_else(|| default_name.cloned())
                        // Never the whole address: it may hold a key, and names are logged.
                        .unwrap_or_else(|| host(url)),
                    include: setting.include,
                    exclude: setting.exclude,
                })
            })
            .collect()
    }

    /// News as currently configured. No feeds when News is switched off.
    pub fn news(&self) -> NewsSettings {
        let settings = self.settings(NEWS);
        let value = |key| effective(&self.defaults, &settings, NEWS, key).0;
        let selected = self.selected_model(NEWS);
        let model = selected
            .as_ref()
            .map_or_else(|| DEFAULT_MODEL.to_string(), |m| m.model.0.clone());
        NewsSettings {
            feeds: if settings.enabled {
                self.news_feeds()
            } else {
                Vec::new()
            },
            prompt: value("prompt").unwrap_or_default(),
            ranker: Ranker::new(
                self.defaults.ai_base_url.clone(),
                selected.and_then(|m| m.key.0),
                &model,
            ),
            model,
        }
    }

    /// Documents as currently configured. No endpoint when something is missing, or a
    /// server token would go to an address chosen in the app.
    pub fn documents(&self) -> DocumentSettings {
        let settings = self.settings(DOCUMENTS);
        let value = |key| effective(&self.defaults, &settings, DOCUMENTS, key);
        let ((url, url_from), (token, token_from)) = (value("url"), value("token"));
        let leaks = url_from == Source::App && token_from == Source::Server;
        let selected = self.selected_model(DOCUMENTS);
        let model = selected
            .as_ref()
            .map_or_else(|| DEFAULT_MODEL.to_string(), |m| m.model.0.clone());
        DocumentSettings {
            enabled: settings.enabled,
            endpoint: PaperlessEndpoint::new(url, token).filter(|_| !leaks),
            prompt: value("prompt").0.unwrap_or_default(),
            judge: Judge::new(
                self.defaults.ai_base_url.clone(),
                selected.and_then(|m| m.key.0),
                &model,
            ),
            model,
            web_url: value("web_url").0,
        }
    }

    /// The server's instances in their order, then those added in the app. Whether
    /// Home Assistant as a whole is on is `is_enabled(HOME_ASSISTANT)`.
    pub fn instances(&self) -> Vec<Instance> {
        let changed = self.settings(HOME_ASSISTANT).instances;
        let server = &self.defaults.ha_instances;
        let added = changed
            .keys()
            .filter(|name| !server.iter().any(|d| d.name == **name));
        server
            .iter()
            .map(|d| (&d.name, Some(d)))
            .chain(added.map(|name| (name, None)))
            .filter_map(|(name, default)| {
                let setting = changed.get(name).cloned().unwrap_or_default();
                if setting.removed {
                    return None;
                }
                let value = |key: &str, server: Option<&String>| match setting.values.get(key) {
                    Some(value) => (Some(value.clone()), Source::App),
                    None => match server {
                        Some(value) => (Some(value.clone()), Source::Server),
                        None => (None, Source::Unset),
                    },
                };
                Some(Instance {
                    name: name.clone(),
                    enabled: setting.enabled,
                    source: if default.is_some() {
                        Source::Server
                    } else {
                        Source::App
                    },
                    url: value("url", default.and_then(|d| d.url.as_ref())),
                    token: value("token", default.and_then(|d| d.token.as_ref())),
                    roles: setting.roles,
                })
            })
            .collect()
    }

    /// The server's service checks in their order, then those added in the app.
    pub fn checks(&self) -> Vec<CheckEntry> {
        let changed = self.settings(CHECKS).instances;
        let server = &self.defaults.infra.checks;
        let added = changed
            .keys()
            .filter(|name| !server.iter().any(|d| d.name == **name));
        server
            .iter()
            .map(|d| (&d.name, Some(d)))
            .chain(added.map(|name| (name, None)))
            .filter_map(|(name, default)| {
                let setting = changed.get(name).cloned().unwrap_or_default();
                if setting.removed {
                    return None;
                }
                let values = CHECK_FIELDS
                    .iter()
                    .map(|field| {
                        let server = default.and_then(|d| d.values.get(field.key));
                        match (setting.values.get(field.key), server) {
                            (Some(v), _) => (field.key, Some(v.clone()), Source::App),
                            (None, Some(v)) => (field.key, Some(v.clone()), Source::Server),
                            (None, None) => (field.key, None, Source::Unset),
                        }
                    })
                    .collect();
                Some(CheckEntry {
                    name: name.clone(),
                    enabled: setting.enabled,
                    source: if default.is_some() {
                        Source::Server
                    } else {
                        Source::App
                    },
                    values,
                })
            })
            .collect()
    }

    /// All enabled connectors.
    pub fn active(&self) -> Vec<Arc<dyn Connector>> {
        CONNECTORS.iter().filter_map(|c| self.build(c.id)).collect()
    }

    /// Validate and save a change. Nothing is applied when any part of it is invalid.
    pub fn update(&self, connector: &Descriptor, change: Change) -> Result<(), UpdateError> {
        let mut all = self.settings.lock().expect("settings mutex poisoned");
        let mut next = all.clone();
        let models = next.get(MODELS).cloned().unwrap_or_default();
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
                    if field.kind == FieldKind::Model
                        && !models_from(&self.defaults, &models)
                            .iter()
                            .any(|m| m.name == value)
                    {
                        return Err(UpdateError::Invalid("unknown model".to_string()));
                    }
                    entry.values.insert(key, value);
                }
            }
        }
        if !change.accounts.is_empty() && connector.id != MAIL {
            return Err(UpdateError::Invalid(
                "this connector has no accounts".to_string(),
            ));
        }
        for (name, enabled) in change.accounts {
            let name = validate_account(&name).map_err(UpdateError::Invalid)?;
            let configured = self.defaults.mail_accounts.contains(&name);
            match enabled {
                Some(true) => entry.accounts.insert(name, AccountSetting::On),
                Some(false) => entry.accounts.insert(name, AccountSetting::Off),
                None if configured => entry.accounts.insert(name, AccountSetting::Removed),
                None => entry.accounts.remove(&name),
            };
        }
        if entry.accounts.len() > MAX_ACCOUNTS {
            return Err(UpdateError::Invalid("too many mail accounts".to_string()));
        }
        if !change.instances.is_empty() && ![HOME_ASSISTANT, CHECKS].contains(&connector.id) {
            return Err(UpdateError::Invalid(
                "this connector has no instances".to_string(),
            ));
        }
        for (name, change) in change.instances {
            let name = validate_instance(&name).map_err(UpdateError::Invalid)?;
            self.change_instance(connector.id, entry, name, change)
                .map_err(UpdateError::Invalid)?;
        }
        if !change.feeds.is_empty() && connector.id != NEWS {
            return Err(UpdateError::Invalid(
                "this connector has no feeds".to_string(),
            ));
        }
        for (url, change) in change.feeds {
            self.change_feed(entry, &url, change)
                .map_err(UpdateError::Invalid)?;
        }
        // A server secret must not be sent to an address chosen in the app.
        let paired = match connector.id {
            LITELLM => Some((
                "base_url",
                "api_key",
                "enter the LiteLLM API key together with a new LiteLLM URL",
            )),
            MAIL => Some((
                "url",
                "token",
                "enter the mail server token together with a new mail server URL",
            )),
            CALENDAR_CALDAV => Some((
                "url",
                "password",
                "enter the password together with a new CalDAV URL",
            )),
            DOCUMENTS => Some((
                "url",
                "token",
                "enter the Paperless MCP token together with a new Paperless MCP URL",
            )),
            PROXMOX | PBS | K3S => {
                Some(("url", "token", "enter the token together with a new URL"))
            }
            TRUENAS => Some((
                "url",
                "api_key",
                "enter the API key together with a new TrueNAS URL",
            )),
            _ => None,
        };
        if let Some((url, secret, message)) = paired {
            let source = |key| effective(&self.defaults, entry, connector.id, key).1;
            if source(url) == Source::App && source(secret) == Source::Server {
                return Err(UpdateError::Invalid(message.to_string()));
            }
        }
        self.save(&next).map_err(UpdateError::Save)?;
        *all = next;
        Ok(())
    }

    fn change_instance(
        &self,
        connector: &str,
        entry: &mut Settings,
        name: String,
        change: Option<InstanceChange>,
    ) -> Result<(), String> {
        let checks = connector == CHECKS;
        let server_names: Vec<&String> = if checks {
            self.defaults.infra.checks.iter().map(|d| &d.name).collect()
        } else {
            self.defaults.ha_instances.iter().map(|d| &d.name).collect()
        };
        let fields: &[Field] = if checks {
            &CHECK_FIELDS
        } else {
            &INSTANCE_FIELDS
        };
        let server = server_names.contains(&&name);
        let Some(change) = change else {
            if server {
                // The app's values and mapping go with it.
                let removed = InstanceSetting {
                    removed: true,
                    ..InstanceSetting::default()
                };
                entry.instances.insert(name, removed);
            } else {
                entry.instances.remove(&name);
            }
            return Ok(());
        };
        if !server && !entry.instances.contains_key(&name) {
            // Names that only differ in case would be confused with each other.
            let taken = entry
                .instances
                .keys()
                .chain(server_names.iter().copied())
                .any(|other| other.eq_ignore_ascii_case(&name));
            if taken {
                return Err("an instance with this name exists already".to_string());
            }
        }
        let instance = entry.instances.entry(name.clone()).or_default();
        instance.removed = false;
        if let Some(enabled) = change.enabled {
            instance.enabled = enabled;
        }
        for (key, value) in change.values {
            let field = fields
                .iter()
                .find(|f| f.key == key)
                .ok_or_else(|| format!("unknown setting: {key}"))?;
            match value {
                None => {
                    instance.values.remove(&key);
                }
                Some(value) => {
                    let value = validate(field, &value)?;
                    if key == "status" && Expected::parse(&value).is_none() {
                        return Err(format!("{} looks like 200 or 200-299", field.label));
                    }
                    instance.values.insert(key, value);
                }
            }
        }
        if checks && !change.roles.is_empty() {
            return Err("a service check has no roles".to_string());
        }
        for (key, ids) in change.roles {
            let role = ha::role(&key).ok_or_else(|| format!("unknown role: {key}"))?;
            let ids = validate_entities(role, &ids)?;
            if ids.is_empty() {
                instance.roles.remove(&key);
            } else {
                instance.roles.insert(key, ids);
            }
        }
        let has_app_url = instance.values.contains_key("url");
        let server_token = !instance.values.contains_key("token")
            && self
                .defaults
                .ha_instances
                .iter()
                .any(|d| d.name == name && d.token.is_some());
        if !checks && has_app_url && server_token {
            return Err(
                "enter the Home Assistant token together with a new Home Assistant URL".to_string(),
            );
        }
        let limit = if checks { MAX_CHECKS } else { MAX_INSTANCES };
        if entry.instances.len() > limit {
            return Err(if checks {
                "too many service checks".to_string()
            } else {
                "too many Home Assistant instances".to_string()
            });
        }
        Ok(())
    }

    fn change_feed(
        &self,
        entry: &mut Settings,
        url: &str,
        change: Option<FeedChange>,
    ) -> Result<(), String> {
        let url = url.trim();
        let is_default = self.defaults.news_feeds.iter().any(|d| d.url == url);
        let Some(change) = change else {
            if is_default {
                let removed = FeedSetting {
                    removed: true,
                    ..FeedSetting::default()
                };
                entry.feeds.insert(url.to_string(), removed);
            } else {
                entry.feeds.remove(url);
            }
            return Ok(());
        };
        let address = Field {
            key: "url",
            label: "Feed URL",
            kind: FieldKind::Url,
        };
        let url = validate(&address, url)?;
        let feed = entry.feeds.entry(url).or_default();
        feed.removed = false;
        if let Some(name) = change.name {
            let name = name.trim();
            if name.chars().count() > MAX_WORD_CHARS || name.chars().any(char::is_control) {
                return Err("a feed name is one short line".to_string());
            }
            feed.name = (!name.is_empty()).then(|| name.to_string());
        }
        if let Some(words) = change.include {
            feed.include = validate_words(&words)?;
        }
        if let Some(words) = change.exclude {
            feed.exclude = validate_words(&words)?;
        }
        if entry.feeds.len() > MAX_FEEDS {
            return Err("too many feeds".to_string());
        }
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

fn models_from(defaults: &ConnectorDefaults, settings: &Settings) -> Vec<ModelEntry> {
    let added = settings
        .models
        .keys()
        .filter(|name| *name != DEFAULT_MODEL_ENTRY)
        .map(String::as_str);
    std::iter::once(DEFAULT_MODEL_ENTRY)
        .chain(added)
        .map(|name| {
            let app = settings.models.get(name);
            let value =
                |key: &str, server: Option<&String>| match app.and_then(|m| m.values.get(key)) {
                    Some(value) => (Some(value.clone()), Source::App),
                    None => match server.filter(|_| name == DEFAULT_MODEL_ENTRY) {
                        Some(value) => (Some(value.clone()), Source::Server),
                        None => (None, Source::Unset),
                    },
                };
            let (model, source) = value("model", defaults.ai_model.as_ref());
            ModelEntry {
                name: name.to_string(),
                model: (model.unwrap_or_else(|| DEFAULT_MODEL.to_string()), source),
                key: value("key", defaults.ai_key.as_ref()),
            }
        })
        .collect()
}

/// Mail used to hold its model and key itself; what was entered there becomes the
/// default model.
fn move_mail_model(settings: &mut BTreeMap<String, Settings>) {
    let Some(mail) = settings.get_mut(MAIL) else {
        return;
    };
    let old: Vec<(&str, String)> = [("ai_model", "model"), ("ai_key", "key")]
        .into_iter()
        .filter_map(|(old, new)| Some((new, mail.values.remove(old)?)))
        .collect();
    if old.is_empty() {
        return;
    }
    let models = &mut settings.entry(MODELS.to_string()).or_default().models;
    let default = models.entry(DEFAULT_MODEL_ENTRY.to_string()).or_default();
    for (key, value) in old {
        default.values.entry(key.to_string()).or_insert(value);
    }
}

/// A name is part of the history key and of the environment variable names.
pub(crate) fn validate_instance(name: &str) -> Result<String, String> {
    let name = name.trim();
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_');
    if name.is_empty() || name.len() > MAX_INSTANCE_LEN || !name.chars().all(allowed) {
        return Err("an instance name is up to 32 letters, digits, spaces, '-' or '_'".to_string());
    }
    Ok(name.to_string())
}

fn validate_entities(role: &ha::Role, ids: &[String]) -> Result<Vec<String>, String> {
    let label = role.label;
    let part = |p: &str| {
        !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let mut valid: Vec<String> = Vec::new();
    for id in ids.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
        let well_formed = id.len() <= 255
            && id
                .split_once('.')
                .is_some_and(|(domain, object)| part(domain) && part(object));
        if !well_formed {
            return Err(format!("{label}: an entity id looks like sensor.name"));
        }
        if !valid.iter().any(|v| v == id) {
            valid.push(id.to_string());
        }
    }
    let limit = if role.multiple { MAX_ENTITIES } else { 1 };
    if valid.len() > limit {
        return Err(format!("{label} takes at most {limit} entities"));
    }
    Ok(valid)
}

fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "feed".to_string())
}

fn validate_words(words: &[String]) -> Result<Vec<String>, String> {
    let words: Vec<String> = words
        .iter()
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty())
        .collect();
    let long = |w: &String| w.chars().count() > MAX_WORD_CHARS || w.chars().any(char::is_control);
    if words.len() > MAX_WORDS || words.iter().any(long) {
        return Err("include and exclude take up to 20 short words or phrases".to_string());
    }
    Ok(words)
}

fn validate_account(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty()
        || name.len() > MAX_ACCOUNT_LEN
        || name.chars().any(|c| c.is_control() || c == ',')
    {
        return Err("an account name must be a single short line without commas".to_string());
    }
    Ok(name.to_string())
}

/// Error messages name the field, never the value.
fn validate(field: &Field, value: &str) -> Result<String, String> {
    let value = value.trim();
    let label = field.label;
    if field.kind == FieldKind::Multiline {
        let value = value.replace("\r\n", "\n");
        let odd = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
        if value.chars().count() > MAX_PROMPT_CHARS || value.chars().any(odd) {
            return Err(format!(
                "{label} takes up to {MAX_PROMPT_CHARS} characters of text"
            ));
        }
        return Ok(value);
    }
    if value.is_empty() || value.len() > MAX_VALUE_LEN || value.chars().any(char::is_control) {
        return Err(format!("{label} must be a single non-empty line"));
    }
    if let FieldKind::Number { max } = field.kind {
        if !value.parse().is_ok_and(|n: u32| (1..=max).contains(&n)) {
            return Err(format!("{label}: a whole number from 1 to {max}"));
        }
    }
    if field.kind == FieldKind::Switch && !matches!(value, "true" | "false") {
        return Err(format!("{label} is true or false"));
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
