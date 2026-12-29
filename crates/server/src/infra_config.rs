//! What the registry knows about the infrastructure connectors: their settings, the
//! server's defaults and what one poll has to do.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use lios_connectors::infra::{checks, k3s, pbs, proxmox, truenas, Api};

use crate::connectors::{CheckEntry, Field, FieldKind, Registry, Source};

pub const CHECKS: &str = checks::SOURCE;
pub const PROXMOX: &str = proxmox::SOURCE;
pub const PBS: &str = pbs::SOURCE;
pub const K3S: &str = k3s::SOURCE;
pub const TRUENAS: &str = truenas::SOURCE;

/// In the order the app lists them.
pub const INFRA: [&str; 5] = [CHECKS, PROXMOX, PBS, K3S, TRUENAS];

pub const DEFAULT_PERCENT: u32 = 90;
pub const DEFAULT_MAX_AGE_DAYS: u32 = 8;
pub const DEFAULT_TASK_WINDOW_DAYS: u32 = 3;
pub const DEFAULT_PENDING_MINUTES: u32 = 10;
pub const DEFAULT_FAILED_JOB_POD_HOURS: u32 = 24;

const fn field(key: &'static str, label: &'static str, kind: FieldKind) -> Field {
    Field { key, label, kind }
}

const URL: Field = field("url", "URL", FieldKind::Url);
const INSECURE: Field = field(
    "insecure",
    "Accept a self-signed certificate",
    FieldKind::Switch,
);
const USAGE: Field = field(
    "threshold_percent",
    "Warn above this usage in percent (default 90)",
    FieldKind::Number { max: 100 },
);

pub const PROXMOX_FIELDS: &[Field] = &[
    URL,
    field(
        "token",
        "API token (user@realm!name=secret)",
        FieldKind::Secret,
    ),
    INSECURE,
    USAGE,
];

pub const PBS_FIELDS: &[Field] = &[
    URL,
    field(
        "token",
        "API token (user@realm!name:secret)",
        FieldKind::Secret,
    ),
    INSECURE,
    field(
        "max_age_days",
        "Backup overdue after days (default 8)",
        FieldKind::Number { max: 365 },
    ),
    field(
        "task_window_days",
        "Failed tasks of the last days (default 3)",
        FieldKind::Number { max: 90 },
    ),
    USAGE,
    field(
        "exclude",
        "Excluded backup groups (kind/id or id, one per line)",
        FieldKind::Multiline,
    ),
];

pub const K3S_FIELDS: &[Field] = &[
    field("url", "API URL (empty inside the cluster)", FieldKind::Url),
    field(
        "token",
        "Service account token (empty inside the cluster)",
        FieldKind::Secret,
    ),
    field("ca_cert", "CA certificate (PEM)", FieldKind::Multiline),
    INSECURE,
    field(
        "exclude_namespaces",
        "Excluded namespaces",
        FieldKind::Multiline,
    ),
    field(
        "pending_minutes",
        "Pod pending too long after minutes (default 10)",
        FieldKind::Number { max: 1440 },
    ),
    field(
        "failed_job_pod_hours",
        "Ignore failed Job pods older than hours (default 24)",
        FieldKind::Number { max: 8760 },
    ),
];

pub const TRUENAS_FIELDS: &[Field] = &[
    field("url", "URL (https)", FieldKind::Url),
    field("api_key", "API key", FieldKind::Secret),
    INSECURE,
    USAGE,
];

/// What every service check is configured with.
pub const CHECK_FIELDS: [Field; 5] = [
    URL,
    field(
        "status",
        "Expected HTTP status (200 or 200-299, default 200-299)",
        FieldKind::Text,
    ),
    field("keyword", "Text the page must contain", FieldKind::Text),
    field(
        "timeout_secs",
        "Timeout in seconds (default 10)",
        FieldKind::Number { max: 30 },
    ),
    INSECURE,
];

/// A service check named by the server environment.
#[derive(Clone)]
pub struct CheckDefault {
    pub name: String,
    pub values: BTreeMap<&'static str, String>,
}

/// How a server inside a cluster reaches its own API.
#[derive(Clone)]
pub struct InCluster {
    pub url: String,
    /// Read at every poll: the cluster rotates it.
    pub token_path: PathBuf,
    pub ca_path: PathBuf,
}

/// The server's defaults. No `Debug`: it holds tokens.
#[derive(Clone, Default)]
pub struct InfraDefaults {
    /// By connector id and field key.
    pub values: BTreeMap<(&'static str, &'static str), String>,
    pub checks: Vec<CheckDefault>,
    pub in_cluster: Option<InCluster>,
}

/// The environment variable of a connector's field.
const VARIABLES: [(&str, &str, &str); 22] = [
    (PROXMOX, "url", "LIOS_PROXMOX_URL"),
    (PROXMOX, "token", "LIOS_PROXMOX_TOKEN"),
    (PROXMOX, "insecure", "LIOS_PROXMOX_INSECURE"),
    (
        PROXMOX,
        "threshold_percent",
        "LIOS_PROXMOX_THRESHOLD_PERCENT",
    ),
    (PBS, "url", "LIOS_PBS_URL"),
    (PBS, "token", "LIOS_PBS_TOKEN"),
    (PBS, "insecure", "LIOS_PBS_INSECURE"),
    (PBS, "max_age_days", "LIOS_PBS_MAX_AGE_DAYS"),
    (PBS, "task_window_days", "LIOS_PBS_TASK_WINDOW_DAYS"),
    (PBS, "threshold_percent", "LIOS_PBS_THRESHOLD_PERCENT"),
    (PBS, "exclude", "LIOS_PBS_EXCLUDE"),
    (K3S, "url", "LIOS_K3S_URL"),
    (K3S, "token", "LIOS_K3S_TOKEN"),
    (K3S, "ca_cert", "LIOS_K3S_CA_CERT"),
    (K3S, "insecure", "LIOS_K3S_INSECURE"),
    (K3S, "exclude_namespaces", "LIOS_K3S_EXCLUDE_NAMESPACES"),
    (K3S, "pending_minutes", "LIOS_K3S_PENDING_MINUTES"),
    (K3S, "failed_job_pod_hours", "LIOS_K3S_FAILED_JOB_POD_HOURS"),
    (TRUENAS, "url", "LIOS_TRUENAS_URL"),
    (TRUENAS, "api_key", "LIOS_TRUENAS_API_KEY"),
    (TRUENAS, "insecure", "LIOS_TRUENAS_INSECURE"),
    (
        TRUENAS,
        "threshold_percent",
        "LIOS_TRUENAS_THRESHOLD_PERCENT",
    ),
];

impl InfraDefaults {
    /// `LIOS_CHECKS` names the checks; `LIOS_CHECK_<NAME>_URL`, `_STATUS`, `_KEYWORD`,
    /// `_TIMEOUT_SECS` and `_INSECURE` are each one's defaults.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut defaults = Self::default();
        for (id, key, name) in VARIABLES.iter() {
            if let Some(value) = var(name) {
                defaults.values.insert((id, key), value);
            }
        }
        let names = var("LIOS_CHECKS").unwrap_or_default();
        let mut keys: Vec<String> = Vec::new();
        for name in names.split(',').filter(|n| !n.trim().is_empty()) {
            let name = crate::connectors::validate_instance(name)
                .map_err(|e| format!("LIOS_CHECKS: {e}"))?;
            let key = name.to_ascii_uppercase().replace([' ', '-'], "_");
            if keys.contains(&key) {
                return Err("LIOS_CHECKS names a check twice".to_string());
            }
            let values = CHECK_FIELDS
                .iter()
                .filter_map(|f| {
                    let suffix = f.key.to_ascii_uppercase();
                    Some((f.key, var(&format!("LIOS_CHECK_{key}_{suffix}"))?))
                })
                .collect();
            defaults.checks.push(CheckDefault { name, values });
            keys.push(key);
        }
        let account = PathBuf::from("/var/run/secrets/kubernetes.io/serviceaccount");
        let token_path = account.join("token");
        if let (Some(host), true) = (var("KUBERNETES_SERVICE_HOST"), token_path.exists()) {
            let port = var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|| "443".to_string());
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host
            };
            defaults.in_cluster = Some(InCluster {
                url: format!("https://{host}:{port}"),
                token_path,
                ca_path: account.join("ca.crt"),
            });
        }
        Ok(defaults)
    }
}

/// What one poll reads.
pub enum Plan {
    Checks(Vec<checks::Check>),
    Proxmox(Api, f64),
    Pbs(Api, pbs::Limits),
    K3s(Api, k3s::Options),
    Truenas(Api, f64),
}

pub enum Setup {
    Off,
    NotConfigured,
    /// Something is set, but not enough; says what.
    Incomplete(String),
    /// `target` tells stored findings of one address from those of another.
    Ready {
        target: String,
        plan: Plan,
    },
}

fn switch(value: Option<String>) -> bool {
    matches!(value.as_deref(), Some("true" | "1"))
}

/// Entries separated by commas or white space.
fn words(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

fn number(value: Option<String>, default: u32) -> u32 {
    value
        .and_then(|v| v.trim().parse().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

impl Registry {
    pub fn infra_setup(&self, id: &str) -> Setup {
        if !self.is_enabled(id) {
            return Setup::Off;
        }
        if id == CHECKS {
            return checks_setup(&self.checks());
        }
        let secret_key = if id == TRUENAS { "api_key" } else { "token" };
        let value = |key: &str| self.value(id, key);
        let (mut url, url_from) = value("url");
        let (mut secret, secret_from) = value(secret_key);
        if url_from == Source::App && secret_from == Source::Server {
            return Setup::Incomplete("enter the token together with the URL".to_string());
        }
        let mut ca_pem = value("ca_cert").0.filter(|c| !c.trim().is_empty());
        if id == K3S && url.is_none() {
            if let Some(cluster) = &self.defaults().infra.in_cluster {
                url = Some(cluster.url.clone());
                // The cluster's own token never goes to another address: there is
                // none set here.
                if secret.is_none() {
                    secret = std::fs::read_to_string(&cluster.token_path)
                        .ok()
                        .map(|t| t.trim().to_string());
                }
                if ca_pem.is_none() {
                    ca_pem = std::fs::read_to_string(&cluster.ca_path).ok();
                }
            }
        }
        let (url, secret) = match (url, secret) {
            (Some(url), Some(secret)) => (url, secret),
            (None, None) => return Setup::NotConfigured,
            (None, _) => return Setup::Incomplete("the URL is not set".to_string()),
            (_, None) => return Setup::Incomplete("the token is not set".to_string()),
        };
        let authorization = match id {
            PROXMOX => proxmox::authorization(&secret),
            PBS => pbs::authorization(&secret),
            K3S => k3s::authorization(&secret),
            // TrueNAS takes the key in its login call, not in a header.
            _ => secret.clone(),
        };
        let api = Api {
            url: url.clone(),
            authorization,
            insecure: switch(value("insecure").0),
            ca_pem,
        };
        let percent = f64::from(number(value("threshold_percent").0, DEFAULT_PERCENT).min(100));
        let plan = match id {
            PROXMOX => Plan::Proxmox(api, percent),
            PBS => Plan::Pbs(
                api,
                pbs::Limits {
                    max_age_days: number(value("max_age_days").0, DEFAULT_MAX_AGE_DAYS).into(),
                    task_window_days: number(value("task_window_days").0, DEFAULT_TASK_WINDOW_DAYS)
                        .into(),
                    usage_percent: percent,
                    exclude: words(value("exclude").0),
                },
            ),
            K3S => Plan::K3s(
                api,
                k3s::Options {
                    excluded_namespaces: words(value("exclude_namespaces").0),
                    pending_minutes: number(value("pending_minutes").0, DEFAULT_PENDING_MINUTES)
                        .into(),
                    failed_job_pod_hours: number(
                        value("failed_job_pod_hours").0,
                        DEFAULT_FAILED_JOB_POD_HOURS,
                    )
                    .into(),
                },
            ),
            _ => Plan::Truenas(api, percent),
        };
        Setup::Ready { target: url, plan }
    }
}

/// `None` without a usable address or expected status.
pub fn check_of(entry: &CheckEntry) -> Option<checks::Check> {
    let value = |key: &str| entry.value(key).0.map(str::to_string);
    Some(checks::Check {
        name: entry.name.clone(),
        url: value("url")?,
        expected: match value("status") {
            Some(text) => checks::Expected::parse(&text)?,
            None => checks::Expected::default(),
        },
        keyword: value("keyword"),
        timeout: Duration::from_secs(
            u64::from(number(
                value("timeout_secs"),
                checks::DEFAULT_TIMEOUT_SECS as u32,
            ))
            .min(checks::MAX_TIMEOUT_SECS),
        ),
        insecure: switch(value("insecure")),
    })
}

fn checks_setup(entries: &[CheckEntry]) -> Setup {
    let enabled: Vec<&CheckEntry> = entries.iter().filter(|e| e.enabled).collect();
    if enabled.is_empty() {
        return Setup::NotConfigured;
    }
    Setup::Ready {
        target: String::new(),
        plan: Plan::Checks(
            enabled
                .iter()
                .map(|e| check_of(e).unwrap_or_else(|| checks::Check::unusable(&e.name)))
                .collect(),
        ),
    }
}
