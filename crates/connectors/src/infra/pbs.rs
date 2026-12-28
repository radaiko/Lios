//! Proxmox Backup Server: the age of each backup group's last backup, failed tasks and
//! how full the datastores are.

use chrono::{DateTime, TimeZone, Utc};
use lios_connector_sdk::{ConnectorError, FindingKind, Severity};
use serde_json::Value;

use super::{list, percent, Api, Client, Collector, Report};

pub const SOURCE: &str = "pbs";
const TASK_LIMIT: usize = 500;

/// The `Authorization` header for a token `user@realm!name:secret`.
pub fn authorization(token: &str) -> String {
    format!("PBSAPIToken={token}")
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_age_days: i64,
    pub task_window_days: i64,
    pub usage_percent: f64,
    /// Backup groups left out: `id` or `kind/id`, with `store:` in front for one datastore.
    pub exclude: Vec<String>,
}

impl Limits {
    fn excluded(&self, store: &str, kind: &str, id: &str) -> bool {
        self.exclude.iter().any(|entry| {
            let group = match entry.split_once(':') {
                Some((only, group)) if only == store => group,
                Some(_) => return false,
                None => entry,
            };
            group == id || group.split_once('/') == Some((kind, id))
        })
    }
}

fn time(value: &Value) -> Option<DateTime<Utc>> {
    Utc.timestamp_opt(value.as_i64()?, 0).single()
}

/// Names go into a query; PBS allows nothing in them that would need more than this.
fn query(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('/', "%2F")
        .replace('&', "%26")
}

pub async fn read(api: &Api, limits: Limits, now: DateTime<Utc>) -> Result<Report, ConnectorError> {
    let client = Client::new(api)?;
    let mut out = Collector::new(SOURCE, now);
    let body = client
        .get("/api2/json/status/datastore-usage", "datastores")
        .await?;
    let stores = list(&body, Some("data"), "datastores")?;
    if stores.is_empty() {
        out.gap(
            &[FindingKind::Storage, FindingKind::Backup],
            "no datastore is visible to this token",
        );
    }
    let mut groups = 0;
    for store in stores {
        let Some(name) = store["store"].as_str() else {
            out.gap(&[FindingKind::Storage], "a datastore without a name");
            continue;
        };
        if store["error"].is_string() {
            let detail = "the datastore is not available";
            out.add(FindingKind::Storage, name, Severity::Failed, detail, None);
            continue;
        }
        match percent(store["used"].as_f64(), store["total"].as_f64()) {
            Some(used) => {
                let severity = if used > limits.usage_percent {
                    Severity::Warning
                } else {
                    Severity::Ok
                };
                let detail = format!("{used:.0} % used");
                out.add(FindingKind::Storage, name, severity, detail, None);
            }
            None => out.gap(
                &[FindingKind::Storage],
                format!("{name}: usage is not reported"),
            ),
        }
        groups += backups(&client, &mut out, name, &limits).await;
    }
    if !stores.is_empty() && groups == 0 {
        out.gap(&[FindingKind::Backup], "no backup group is visible");
    }
    tasks(&client, &mut out, limits.task_window_days).await;
    Ok(out.report)
}

/// The number of backup groups of a datastore, over all its namespaces.
async fn backups(client: &Client<'_>, out: &mut Collector, store: &str, limits: &Limits) -> usize {
    let what = format!("{store}: namespaces");
    let path = format!("/api2/json/admin/datastore/{store}/namespace");
    let namespaces: Vec<String> = match client.get(&path, &what).await {
        Ok(body) => body["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| n["ns"].as_str().map(str::to_string))
            .collect(),
        // Before PBS 2.2 there are none.
        Err(e) if e.status == Some(404) => Vec::new(),
        Err(e) => {
            out.gap(&[FindingKind::Backup], e.message);
            Vec::new()
        }
    };
    let namespaces = if namespaces.is_empty() {
        vec![String::new()]
    } else {
        namespaces
    };
    let mut count = 0;
    for ns in namespaces {
        let what = format!("{store}: backup groups");
        let mut path = format!("/api2/json/admin/datastore/{store}/groups");
        if !ns.is_empty() {
            path = format!("{path}?ns={}", query(&ns));
        }
        let Some(body) = out.part(&[FindingKind::Backup], client.get(&path, &what).await) else {
            continue;
        };
        let Some(groups) = out.part(&[FindingKind::Backup], list(&body, Some("data"), &what))
        else {
            continue;
        };
        for group in groups {
            let (Some(kind), Some(id)) =
                (group["backup-type"].as_str(), group["backup-id"].as_str())
            else {
                out.gap(&[FindingKind::Backup], what.clone());
                continue;
            };
            count += 1;
            let ns = if ns.is_empty() {
                String::new()
            } else {
                format!("{ns}/")
            };
            let mut name = format!("{store}:{ns}{kind}/{id}");
            if let Some(comment) = group["comment"].as_str().filter(|c| !c.is_empty()) {
                name = format!("{} ({name})", super::short(comment));
            }
            if limits.excluded(store, kind, id) {
                out.report.ignored.push((FindingKind::Backup, name));
                continue;
            }
            let Some(last) = time(&group["last-backup"]) else {
                let detail = "no finished backup";
                out.add(FindingKind::Backup, name, Severity::Failed, detail, None);
                continue;
            };
            let age = out.now - last;
            let (severity, detail) = if age > chrono::Duration::days(limits.max_age_days) {
                (
                    Severity::Failed,
                    format!("overdue: last backup {} days ago", age.num_days()),
                )
            } else {
                (
                    Severity::Ok,
                    format!("last backup {}", last.format("%Y-%m-%d %H:%M UTC")),
                )
            };
            out.add(FindingKind::Backup, name, severity, detail, Some(last));
        }
    }
    count
}

async fn tasks(client: &Client<'_>, out: &mut Collector, window_days: i64) {
    // Without this right the list holds only the token's own tasks, so none.
    let permissions = client.get("/api2/json/access/permissions", "permissions");
    if let Some(body) = out.part(&[FindingKind::Backup], permissions.await) {
        let granted = ["/", "/system", "/system/tasks"]
            .iter()
            .any(|path| !body["data"][path]["Sys.Audit"].is_null());
        if !granted {
            out.gap(
                &[FindingKind::Backup],
                "the token cannot see the tasks (role Audit on /)",
            );
        }
    }
    let since = (out.now - chrono::Duration::days(window_days)).timestamp();
    let path =
        format!("/api2/json/nodes/localhost/tasks?errors=true&since={since}&limit={TASK_LIMIT}");
    let Some(body) = out.part(&[FindingKind::Backup], client.get(&path, "tasks").await) else {
        return;
    };
    let Some(tasks) = out.part(&[FindingKind::Backup], list(&body, Some("data"), "tasks")) else {
        return;
    };
    if tasks.len() >= TASK_LIMIT {
        out.gap(&[FindingKind::Backup], "too many failed tasks to list");
    }
    // One finding per job, its latest run first.
    let mut tasks: Vec<&Value> = tasks.iter().collect();
    tasks.sort_by_key(|t| std::cmp::Reverse(t["starttime"].as_i64()));
    let mut seen = Vec::new();
    for task in tasks {
        let status = task["status"].as_str().unwrap_or("");
        // Still running, or fine.
        if status.is_empty() || status == "OK" {
            continue;
        }
        let kind = task["worker_type"].as_str().unwrap_or("task");
        let name = match task["worker_id"].as_str() {
            Some(id) => format!("{kind} {}", id.replace("\\x3a", ":")),
            None => kind.to_string(),
        };
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        let severity = if status.starts_with("WARNINGS") {
            Severity::Warning
        } else {
            Severity::Failed
        };
        let since = time(&task["starttime"]);
        out.add(
            FindingKind::Backup,
            name,
            severity,
            format!("task: {status}"),
            since,
        );
    }
}
