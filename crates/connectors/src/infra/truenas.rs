//! TrueNAS over its JSON-RPC 2.0 WebSocket API (`/api/current`, since 25.04): pool
//! health and usage, disks, alerts and, before 25.10, SMART results. Only the login
//! and query methods are ever called.
//!
//! TrueNAS' error texts never appear in errors.

use chrono::{DateTime, TimeZone, Utc};
use futures_util::{SinkExt, StreamExt};
use lios_connector_sdk::{ConnectorError, ErrorKind, FindingKind, Severity};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use super::{list, percent, Api, Client, Collector, Report, REQUEST_TIMEOUT};

pub const SOURCE: &str = "truenas";

const PATH: &str = "/api/current";
/// JSON-RPC: the server has no method of that name.
const METHOD_NOT_FOUND: i64 = -32601;

/// TrueNAS revokes an API key that arrives unencrypted.
pub fn safe_address(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    url.scheme() == "https" || matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

/// An authenticated JSON-RPC session, for one read.
struct Session {
    socket: WebSocketStream<reqwest::Upgraded>,
    next_id: u64,
}

impl Session {
    /// `api.authorization` is the API key. Failures to connect are named after
    /// `what`, the first thing that is then missing.
    async fn open(api: &Api, what: &str) -> Result<Self, ConnectorError> {
        let socket = Client::new(api)?
            .websocket(PATH, what)
            .await
            .map_err(|mut e| {
                if e.status == Some(404) {
                    e.message =
                        format!("{what}: no JSON-RPC API here (TrueNAS 25.04 or newer is needed)");
                }
                e
            })?;
        let mut session = Self { socket, next_id: 0 };
        let accepted = session
            .call(
                "auth.login_with_api_key",
                json!([api.authorization]),
                "login",
            )
            .await?;
        if accepted != true {
            return Err(ConnectorError::new(
                ErrorKind::NotConnected,
                Some(401),
                "login: the API key was rejected",
            ));
        }
        Ok(session)
    }

    /// The result of one method. A method the server lacks fails with status 404.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        what: &str,
    ) -> Result<Value, ConnectorError> {
        tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(method, params, what))
            .await
            .map_err(|_| ConnectorError::network(format!("{what}: timed out")))?
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        what: &str,
    ) -> Result<Value, ConnectorError> {
        let lost = || ConnectorError::network(format!("{what}: the connection was lost"));
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.socket
            .send(Message::text(request.to_string()))
            .await
            .map_err(|_| lost())?;
        loop {
            let message = self
                .socket
                .next()
                .await
                .ok_or_else(lost)?
                .map_err(|_| lost())?;
            let Message::Text(text) = message else {
                continue;
            };
            let mut answer: Value = serde_json::from_str(&text).map_err(|_| {
                ConnectorError::parse(format!("{what}: the answer is not valid JSON"))
            })?;
            let error = answer.get("error").filter(|e| !e.is_null());
            // A request the server cannot read is refused without an id. Anything
            // else with another id is a notification.
            if answer["id"] != id && !(answer["id"].is_null() && error.is_some()) {
                continue;
            }
            if let Some(error) = error {
                return Err(call_error(error, what));
            }
            return answer
                .get_mut("result")
                .map(Value::take)
                .ok_or_else(|| ConnectorError::parse(format!("{what}: the answer has no result")));
        }
    }

    async fn close(mut self) {
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, self.socket.close(None)).await;
    }
}

fn call_error(error: &Value, what: &str) -> ConnectorError {
    if error["code"] == METHOD_NOT_FOUND {
        return ConnectorError::http(404, what);
    }
    if error["data"]["errname"] == "EACCES" {
        return ConnectorError::new(
            ErrorKind::Forbidden,
            Some(403),
            format!("{what}: the API key is not allowed to read this"),
        );
    }
    ConnectorError::new(
        ErrorKind::Http,
        None,
        format!("{what}: TrueNAS could not answer"),
    )
}

pub async fn read(api: &Api, threshold: f64, now: DateTime<Utc>) -> Result<Report, ConnectorError> {
    if !safe_address(&api.url) {
        return Err(ConnectorError::new(
            ErrorKind::NotConnected,
            None,
            "use https: TrueNAS revokes an API key sent over http",
        ));
    }
    let mut session = Session::open(api, "pools").await?;
    let mut out = Collector::new(SOURCE, now);
    let body = session.call("pool.query", json!([]), "pools").await?;
    let pools = list(&body, None, "pools")?;
    if pools.is_empty() {
        out.gap(
            &[FindingKind::Storage, FindingKind::Disk],
            "no pool is visible to this key",
        );
    }
    for pool in pools {
        pool_findings(&mut out, pool, threshold);
    }
    if let Some(body) = out.part(
        &[FindingKind::Storage, FindingKind::Disk],
        session.call("alert.list", json!([]), "alerts").await,
    ) {
        if let Some(alerts) = out.part(
            &[FindingKind::Storage, FindingKind::Disk],
            list(&body, None, "alerts"),
        ) {
            for alert in alerts {
                alert_finding(&mut out, alert);
            }
        }
    }
    match session
        .call("smart.test.results", json!([]), "SMART results")
        .await
    {
        Ok(body) => {
            if let Some(disks) = out.part(&[FindingKind::Disk], list(&body, None, "SMART results"))
            {
                for disk in disks {
                    smart(&mut out, disk);
                }
            }
        }
        // Gone since 25.10; TrueNAS raises alerts for failing disks itself.
        Err(e) if e.status == Some(404) => {}
        Err(e) => out.gap(&[FindingKind::Disk], e.message),
    }
    session.close().await;
    Ok(out.report)
}

fn pool_findings(out: &mut Collector, pool: &Value, threshold: f64) {
    let name = pool["name"].as_str().unwrap_or("?");
    let status = pool["status"].as_str().unwrap_or("UNKNOWN");
    let used = percent(pool["allocated"].as_f64(), pool["size"].as_f64());
    let severity = if status != "ONLINE" || pool["healthy"] == false {
        Severity::Failed
    } else if pool["warning"] == true || used.is_some_and(|u| u > threshold) {
        Severity::Warning
    } else {
        Severity::Ok
    };
    let detail = match used {
        Some(used) => format!("{status}, {used:.0} % used"),
        None => {
            out.gap(&[], format!("{name}: usage is not reported"));
            status.to_string()
        }
    };
    out.add(FindingKind::Storage, name, severity, detail, None);
    let Some(topology) = pool["topology"].as_object() else {
        out.gap(
            &[FindingKind::Disk],
            format!("{name}: its disks are not reported"),
        );
        return;
    };
    for (class, vdevs) in topology {
        // An idle spare is not "ONLINE".
        if class == "spare" {
            continue;
        }
        for vdev in vdevs.as_array().into_iter().flatten() {
            members(out, name, vdev);
        }
    }
}

/// The disks of a vdev, however deep.
fn members(out: &mut Collector, pool: &str, vdev: &Value) {
    let children = vdev["children"].as_array().filter(|c| !c.is_empty());
    if let Some(children) = children {
        for child in children {
            members(out, pool, child);
        }
        return;
    }
    let disk = vdev["disk"]
        .as_str()
        .or_else(|| vdev["name"].as_str())
        .unwrap_or("unknown disk");
    let status = vdev["status"].as_str().unwrap_or("UNKNOWN");
    let errors: u64 = ["read_errors", "write_errors", "checksum_errors"]
        .iter()
        .filter_map(|key| vdev["stats"][*key].as_u64())
        .sum();
    let severity = if status != "ONLINE" {
        Severity::Failed
    } else if errors > 0 {
        Severity::Warning
    } else {
        Severity::Ok
    };
    let detail = match errors {
        0 => format!("{status} in {pool}"),
        n => format!("{status} in {pool}, {n} errors"),
    };
    out.add(FindingKind::Disk, disk, severity, detail, None);
}

/// Alert texts are HTML.
fn plain(text: &str) -> String {
    let mut plain = String::new();
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                plain.push(' ');
            }
            _ if !in_tag => plain.push(c),
            _ => {}
        }
    }
    plain
}

fn alert_finding(out: &mut Collector, alert: &Value) {
    if alert["dismissed"] == true {
        return;
    }
    let severity = match alert["level"].as_str() {
        Some("INFO" | "NOTICE") => return,
        Some("WARNING") => Severity::Warning,
        _ => Severity::Failed,
    };
    let class = alert["klass"].as_str().unwrap_or("Alert");
    let upper = class.to_ascii_uppercase();
    let kind = if upper.contains("SMART") || upper.contains("DISK") {
        FindingKind::Disk
    } else {
        FindingKind::Storage
    };
    let since = alert["datetime"]["$date"]
        .as_i64()
        .and_then(|ms| Utc.timestamp_millis_opt(ms).single());
    let detail = plain(alert["formatted"].as_str().unwrap_or(class));
    out.add(kind, format!("Alert: {class}"), severity, detail, since);
}

/// The newest test of a disk, when it failed.
fn smart(out: &mut Collector, disk: &Value) {
    let Some(latest) = disk["tests"].as_array().and_then(|t| t.first()) else {
        return;
    };
    if latest["status"] != "FAILED" {
        return;
    }
    let name = disk["disk"]
        .as_str()
        .or_else(|| disk["name"].as_str())
        .unwrap_or("unknown disk");
    let what = latest["status_verbose"].as_str().unwrap_or("failed");
    let detail = format!("SMART test: {what}");
    out.add(
        FindingKind::Disk,
        format!("SMART {name}"),
        Severity::Failed,
        detail,
        None,
    );
}
