//! TrueNAS over its REST API (`/api/v2.0`): pool health and usage, disks, alerts and
//! SMART results. The REST API is deprecated since 25.04 and gone in TrueNAS 26.

use chrono::{DateTime, TimeZone, Utc};
use lios_connector_sdk::{ConnectorError, FindingKind, Severity};
use serde_json::Value;

use super::{list, percent, Api, Client, Collector, Report};

pub const SOURCE: &str = "truenas";

pub fn authorization(api_key: &str) -> String {
    format!("Bearer {api_key}")
}

/// TrueNAS revokes an API key that arrives unencrypted.
pub fn safe_address(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    url.scheme() == "https" || matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

pub async fn read(api: &Api, threshold: f64, now: DateTime<Utc>) -> Result<Report, ConnectorError> {
    if !safe_address(&api.url) {
        return Err(ConnectorError::new(
            lios_connector_sdk::ErrorKind::NotConnected,
            None,
            "use https: TrueNAS revokes an API key sent over http",
        ));
    }
    let client = Client::new(api)?;
    let mut out = Collector::new(SOURCE, now);
    let body = client
        .get("/api/v2.0/pool", "pools")
        .await
        .map_err(|mut e| {
            if e.status == Some(404) {
                e.message = "pools: no REST API here (TrueNAS 26 removed it)".to_string();
            }
            e
        })?;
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
        client.get("/api/v2.0/alert/list", "alerts").await,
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
    match client
        .get("/api/v2.0/smart/test/results", "SMART results")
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
