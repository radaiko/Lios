//! The infrastructure sources: service checks, Proxmox VE, Proxmox Backup Server,
//! Kubernetes and TrueNAS. All of them only read: `GET` requests, and for TrueNAS
//! query methods over its JSON-RPC WebSocket.
//!
//! Addresses, tokens and response bodies never appear in errors.

pub mod checks;
pub mod k3s;
pub mod pbs;
pub mod proxmox;
pub mod truenas;

use std::time::Duration;

use chrono::{DateTime, Utc};
use lios_connector_sdk::{ConnectorError, ErrorKind, FindingKind, InfraFinding, Severity};
use serde_json::Value;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::WebSocketStream;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_DETAIL_CHARS: usize = 160;

/// What one read of a source found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub findings: Vec<InfraFinding>,
    /// What could not be read. Any entry means the report is not the whole picture.
    pub gaps: Vec<String>,
    /// The kinds of finding those gaps may have hidden.
    pub blind: Vec<FindingKind>,
    /// Seen and left out on purpose: an earlier problem of these is not kept.
    pub ignored: Vec<(FindingKind, String)>,
}

/// Collects the findings of one source.
struct Collector {
    source: &'static str,
    now: DateTime<Utc>,
    report: Report,
}

impl Collector {
    fn new(source: &'static str, now: DateTime<Utc>) -> Self {
        Self {
            source,
            now,
            report: Report::default(),
        }
    }

    fn add(
        &mut self,
        kind: FindingKind,
        name: impl Into<String>,
        severity: Severity,
        detail: impl AsRef<str>,
        since: Option<DateTime<Utc>>,
    ) {
        self.report.findings.push(InfraFinding {
            source: self.source.to_string(),
            kind,
            name: name.into(),
            severity,
            detail: short(detail.as_ref()),
            since,
            observed_at: self.now,
            latency_ms: None,
        });
    }

    fn gap(&mut self, hides: &[FindingKind], what: impl Into<String>) {
        for kind in hides {
            if !self.report.blind.contains(kind) {
                self.report.blind.push(*kind);
            }
        }
        let what = what.into();
        if !self.report.gaps.contains(&what) {
            self.report.gaps.push(what);
        }
    }

    /// The answer of a part that may fail on its own.
    fn part<T>(&mut self, hides: &[FindingKind], result: Result<T, ConnectorError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(e) => {
                self.gap(hides, e.message);
                None
            }
        }
    }
}

/// One line, cut to a length that fits a list row.
fn short(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= MAX_DETAIL_CHARS {
        return line;
    }
    let cut: String = line.chars().take(MAX_DETAIL_CHARS - 1).collect();
    format!("{cut}…")
}

/// Where an API is, and how its certificate is checked. No `Debug`: it holds the token.
#[derive(Clone)]
pub struct Api {
    pub url: String,
    /// The whole `Authorization` header. For TrueNAS the bare API key, which goes
    /// into the login call instead of a header.
    pub authorization: String,
    /// Accept a certificate nobody vouches for.
    pub insecure: bool,
    /// An own certificate authority, PEM.
    pub ca_pem: Option<String>,
}

/// An HTTP client for one read. Redirects are not followed, so that a token never
/// goes anywhere but to the configured address.
struct Client<'a> {
    http: reqwest::Client,
    api: &'a Api,
}

impl<'a> Client<'a> {
    fn new(api: &'a Api) -> Result<Self, ConnectorError> {
        let mut builder = reqwest::Client::builder()
            .user_agent("lios-server")
            // A WebSocket upgrade does not exist in HTTP/2.
            .http1_only()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(api.insecure);
        if let Some(pem) = &api.ca_pem {
            let certificate = reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|_| ConnectorError::parse("the CA certificate cannot be read"))?;
            builder = builder.add_root_certificate(certificate);
        }
        let http = builder
            .build()
            .map_err(|_| ConnectorError::parse("the CA certificate cannot be used"))?;
        Ok(Self { http, api })
    }

    /// Turns `path` into a WebSocket, with the same certificate and redirect rules
    /// as every other request. No credential goes into the handshake.
    async fn websocket(
        &self,
        path: &str,
        what: &str,
    ) -> Result<WebSocketStream<reqwest::Upgraded>, ConnectorError> {
        let url = format!("{}{path}", self.api.url.trim_end_matches('/'));
        let failed = |e: reqwest::Error| {
            ConnectorError::network(format!("{what}: {}", transport_reason(&e)))
        };
        let key = generate_key();
        let response = self
            .http
            .get(url)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", &key)
            .send()
            .await
            .map_err(failed)?;
        let status = response.status();
        if status != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            return Err(ConnectorError::http(status.as_u16(), what));
        }
        let headers = response.headers();
        let connection_upgrade = headers.get_all("Connection").iter().any(|value| {
            value.to_str().is_ok_and(|value| {
                value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
            })
        });
        let mut accepts = headers.get_all("Sec-WebSocket-Accept").iter();
        let accept = match (accepts.next(), accepts.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        };
        let mut upgrades = headers.get_all("Upgrade").iter();
        let upgrade = match (upgrades.next(), upgrades.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        };
        let expected = derive_accept_key(key.as_bytes());
        let accepted = connection_upgrade
            && upgrade.is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
            && accept == Some(expected.as_str())
            && !headers.contains_key("Sec-WebSocket-Extensions")
            && !headers.contains_key("Sec-WebSocket-Protocol");
        if !accepted {
            return Err(ConnectorError::parse(format!(
                "{what}: the answer is not a WebSocket"
            )));
        }
        let upgraded = response.upgrade().await.map_err(failed)?;
        Ok(WebSocketStream::from_raw_socket(upgraded, Role::Client, None).await)
    }

    async fn get(&self, path: &str, what: &str) -> Result<Value, ConnectorError> {
        let url = format!("{}{path}", self.api.url.trim_end_matches('/'));
        let response = self
            .http
            .get(url)
            .header("Accept", "application/json")
            .header("Authorization", &self.api.authorization)
            .send()
            .await
            .map_err(|e| ConnectorError::network(format!("{what}: {}", transport_reason(&e))))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ConnectorError::new(
                ErrorKind::NotConnected,
                Some(401),
                format!("{what}: the token was rejected"),
            ));
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(ConnectorError::new(
                ErrorKind::Forbidden,
                Some(403),
                format!("{what}: the token is not allowed to read this"),
            ));
        }
        if !status.is_success() {
            return Err(ConnectorError::http(status.as_u16(), what));
        }
        response.json().await.map_err(|e| {
            if e.is_timeout() {
                ConnectorError::network(format!("{what}: timed out"))
            } else {
                ConnectorError::parse(format!("{what}: the answer is not valid JSON"))
            }
        })
    }
}

/// Why a request did not get an answer, without the address.
fn transport_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "timed out";
    }
    let mut source: Option<&dyn std::error::Error> = Some(error);
    while let Some(e) = source {
        if format!("{e:?}")
            .to_ascii_lowercase()
            .contains("certificate")
        {
            return "the certificate is not accepted";
        }
        source = e.source();
    }
    if error.is_connect() {
        "no connection"
    } else {
        "the request failed"
    }
}

/// A list, directly or under `key`.
fn list<'a>(
    value: &'a Value,
    key: Option<&str>,
    what: &str,
) -> Result<&'a [Value], ConnectorError> {
    key.map_or(Some(value), |key| value.get(key))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| ConnectorError::parse(format!("{what}: the answer is not a list")))
}

/// Share of `total` in use, in percent.
fn percent(used: Option<f64>, total: Option<f64>) -> Option<f64> {
    let (used, total) = (used?, total?);
    (total > 0.0).then_some(used / total * 100.0)
}
