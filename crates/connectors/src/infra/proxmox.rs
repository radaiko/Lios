//! Proxmox VE: nodes, and the guests that are meant to run (their `onboot` flag).

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use lios_connector_sdk::{ConnectorError, FindingKind, Severity};
use serde_json::Value;

use super::{list, percent, Api, Client, Collector, Report};

pub const SOURCE: &str = "proxmox";
const PARALLEL: usize = 8;

/// The `Authorization` header for a token `user@realm!name=secret`.
pub fn authorization(token: &str) -> String {
    format!("PVEAPIToken={token}")
}

pub async fn read(api: &Api, threshold: f64, now: DateTime<Utc>) -> Result<Report, ConnectorError> {
    let client = Client::new(api)?;
    let mut out = Collector::new(SOURCE, now);
    let body = client.get("/api2/json/nodes", "nodes").await?;
    let nodes = list(&body, Some("data"), "nodes")?;
    if nodes.is_empty() {
        out.gap(
            &[FindingKind::Node, FindingKind::Guest],
            "no node is visible to this token",
        );
    }
    // A token without the rights gets empty lists, not an error.
    let permissions = client.get("/api2/json/access/permissions", "permissions");
    if let Some(body) = out.part(&[], permissions.await) {
        for (right, hides) in [
            ("Sys.Audit", FindingKind::Node),
            ("VM.Audit", FindingKind::Guest),
        ] {
            let granted = body["data"]
                .as_object()
                .is_some_and(|paths| paths.values().any(|p| !p[right].is_null()));
            if !granted {
                out.gap(
                    &[hides],
                    format!("the token lacks {right} (role PVEAuditor)"),
                );
            }
        }
    }
    for node in nodes {
        let Some(name) = node["node"].as_str() else {
            out.gap(&[FindingKind::Node], "a node without a name");
            continue;
        };
        if node["status"] != "online" {
            let status = node["status"].as_str().unwrap_or("unknown");
            let detail = format!("{status}; its guests cannot be checked");
            out.add(FindingKind::Node, name, Severity::Failed, detail, None);
            continue;
        }
        let number = |key: &str| node[key].as_f64();
        let usage = [
            ("CPU", number("cpu").map(|c| c * 100.0)),
            ("RAM", percent(number("mem"), number("maxmem"))),
            ("root disk", percent(number("disk"), number("maxdisk"))),
        ];
        if usage.iter().any(|(_, value)| value.is_none()) {
            out.gap(&[], format!("{name}: usage is not reported"));
        }
        let text: Vec<String> = usage
            .iter()
            .filter_map(|(label, value)| Some(format!("{label} {:.0} %", (*value)?)))
            .collect();
        let over = usage
            .iter()
            .any(|(_, value)| value.is_some_and(|v| v > threshold));
        let severity = if over {
            Severity::Warning
        } else {
            Severity::Ok
        };
        let detail = format!("online, {}", text.join(", "));
        out.add(FindingKind::Node, name, severity, detail, None);
        for kind in ["qemu", "lxc"] {
            guests(&client, &mut out, name, kind).await;
        }
    }
    Ok(out.report)
}

async fn guests(client: &Client<'_>, out: &mut Collector, node: &str, kind: &str) {
    let what = format!("{node}: {kind} guests");
    let path = format!("/api2/json/nodes/{node}/{kind}");
    let Some(body) = out.part(&[FindingKind::Guest], client.get(&path, &what).await) else {
        return;
    };
    let Some(guests) = out.part(&[FindingKind::Guest], list(&body, Some("data"), &what)) else {
        return;
    };
    // Owned, so that the requests below borrow nothing from the list.
    let guests: Vec<(u64, Value)> = guests
        .iter()
        .filter(|g| g["template"].as_u64() != Some(1) && g["template"] != true)
        .filter_map(|g| {
            // A number, or in older releases a string.
            let vmid = g["vmid"]
                .as_u64()
                .or_else(|| g["vmid"].as_str()?.parse().ok())?;
            Some((vmid, g.clone()))
        })
        .collect();
    let configs: Vec<_> = futures_util::stream::iter(guests)
        .map(|(vmid, guest)| {
            let path = format!("{path}/{vmid}/config");
            let what = format!("{node}: config of {vmid}");
            async move {
                let config = client.get(&path, &what).await;
                (vmid, guest, config)
            }
        })
        .buffered(PARALLEL)
        .collect()
        .await;
    for (vmid, guest, config) in configs {
        let Some(config) = out.part(&[FindingKind::Guest], config) else {
            continue;
        };
        let onboot = &config["data"]["onboot"];
        if onboot.as_u64() != Some(1) && onboot != "1" {
            continue;
        }
        let name = match guest["name"].as_str() {
            Some(name) => format!("{name} ({vmid})"),
            None => format!("{vmid}"),
        };
        let status = guest["status"].as_str().unwrap_or("unknown");
        let severity = if status == "running" {
            Severity::Ok
        } else {
            Severity::Failed
        };
        let what = if kind == "qemu" { "VM" } else { "container" };
        let detail = format!("{what} on {node}: {status}");
        out.add(FindingKind::Guest, name, severity, detail, None);
    }
}
