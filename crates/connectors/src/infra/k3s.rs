//! Kubernetes: nodes, failing pods, workloads short of replicas and Longhorn volumes.

use chrono::{DateTime, Utc};
use lios_connector_sdk::{parse_rfc3339, ConnectorError, FindingKind, Severity};
use serde_json::Value;

use super::{list, Api, Client, Collector, Report};

pub const SOURCE: &str = "k3s";

/// Container states that do not sort themselves out.
const FAILING: [&str; 7] = [
    "CrashLoopBackOff",
    "ImagePullBackOff",
    "ErrImagePull",
    "InvalidImageName",
    "CreateContainerConfigError",
    "CreateContainerError",
    "RunContainerError",
];

pub fn authorization(token: &str) -> String {
    format!("Bearer {token}")
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub excluded_namespaces: Vec<String>,
    /// How long a pod may be `Pending`.
    pub pending_minutes: i64,
    /// How old a failed pod of a Job may be and still be reported.
    pub failed_job_pod_hours: i64,
}

impl Options {
    fn excluded(&self, namespace: &str) -> bool {
        self.excluded_namespaces.iter().any(|n| n == namespace)
    }
}

fn condition<'a>(object: &'a Value, kind: &str) -> Option<&'a Value> {
    object["status"]["conditions"]
        .as_array()?
        .iter()
        .find(|c| c["type"] == kind)
}

pub async fn read(
    api: &Api,
    options: &Options,
    now: DateTime<Utc>,
) -> Result<Report, ConnectorError> {
    let client = Client::new(api)?;
    let mut out = Collector::new(SOURCE, now);
    // The first request decides whether the cluster can be reached at all. Nodes are
    // not part of the `view` role, so being refused them is only a gap.
    match client.get("/api/v1/nodes", "nodes").await {
        Ok(body) => nodes(&mut out, &body),
        Err(e) if e.status == Some(403) => out.gap(&[FindingKind::Node], e.message),
        Err(e) => return Err(e),
    }
    if let Some(body) = out.part(
        &[FindingKind::Service],
        client.get("/api/v1/pods", "pods").await,
    ) {
        if let Some(pods) = out.part(&[FindingKind::Service], list(&body, Some("items"), "pods")) {
            for pod in pods {
                pod_finding(&mut out, pod, options);
            }
        }
    }
    for kind in ["deployments", "statefulsets", "daemonsets"] {
        let path = format!("/apis/apps/v1/{kind}");
        let Some(body) = out.part(&[FindingKind::Service], client.get(&path, kind).await) else {
            continue;
        };
        if let Some(items) = out.part(&[FindingKind::Service], list(&body, Some("items"), kind)) {
            for item in items {
                workload(&mut out, item, kind, options);
            }
        }
    }
    match client
        .get("/apis/longhorn.io/v1beta2/volumes", "Longhorn volumes")
        .await
    {
        Ok(body) => {
            if let Some(items) = out.part(
                &[FindingKind::Storage],
                list(&body, Some("items"), "Longhorn volumes"),
            ) {
                for item in items {
                    volume(&mut out, item, options);
                }
            }
        }
        // Longhorn is not installed.
        Err(e) if e.status == Some(404) => {}
        Err(e) => out.gap(&[FindingKind::Storage], e.message),
    }
    Ok(out.report)
}

fn nodes(out: &mut Collector, body: &Value) {
    let Some(nodes) = out.part(&[FindingKind::Node], list(body, Some("items"), "nodes")) else {
        return;
    };
    if nodes.is_empty() {
        out.gap(&[FindingKind::Node], "the cluster lists no node");
    }
    for node in nodes {
        let name = node["metadata"]["name"].as_str().unwrap_or("?");
        let ready = condition(node, "Ready");
        let since = ready.and_then(|c| parse_rfc3339(&c["lastTransitionTime"]));
        if ready.is_none_or(|c| c["status"] != "True") {
            out.add(FindingKind::Node, name, Severity::Failed, "NotReady", since);
            continue;
        }
        let pressure: Vec<&str> = ["DiskPressure", "MemoryPressure", "PIDPressure"]
            .into_iter()
            .filter(|kind| condition(node, kind).is_some_and(|c| c["status"] == "True"))
            .collect();
        if pressure.is_empty() {
            out.add(FindingKind::Node, name, Severity::Ok, "Ready", None);
        } else {
            let detail = pressure.join(", ");
            out.add(FindingKind::Node, name, Severity::Warning, detail, None);
        }
    }
}

fn pod_finding(out: &mut Collector, pod: &Value, options: &Options) {
    let meta = &pod["metadata"];
    let namespace = meta["namespace"].as_str().unwrap_or("");
    let status = &pod["status"];
    let phase = status["phase"].as_str().unwrap_or("Unknown");
    // Done, or on its way out.
    if options.excluded(namespace) || phase == "Succeeded" || meta["deletionTimestamp"].is_string()
    {
        return;
    }
    let name = format!("{namespace}/{}", meta["name"].as_str().unwrap_or("?"));
    let created = parse_rfc3339(&meta["creationTimestamp"]);
    let ready_since = condition(pod, "Ready").and_then(|c| parse_rfc3339(&c["lastTransitionTime"]));
    let containers = ["initContainerStatuses", "containerStatuses"]
        .iter()
        .filter_map(|key| status[*key].as_array())
        .flatten();
    let reason = containers.filter_map(|c| {
        let waiting = c["state"]["waiting"]["reason"].as_str();
        if let Some(reason) = waiting.filter(|r| FAILING.contains(r)) {
            return Some(reason);
        }
        // Between two restarts of a crash loop.
        let ended = &c["state"]["terminated"];
        (phase == "Running" && ended["exitCode"].as_i64().is_some_and(|code| code != 0))
            .then(|| ended["reason"].as_str().unwrap_or("Error"))
    });
    if let Some(reason) = reason.into_iter().next() {
        let since = ready_since.or(created);
        out.add(FindingKind::Service, name, Severity::Failed, reason, since);
        return;
    }
    match phase {
        "Failed" => {
            // A Job keeps its failed pods as history; a Job that goes on failing
            // makes new ones.
            let of_job = meta["ownerReferences"]
                .as_array()
                .is_some_and(|owners| owners.iter().any(|o| o["kind"] == "Job"));
            let limit = chrono::Duration::hours(options.failed_job_pod_hours);
            if of_job && created.is_some_and(|at| out.now - at > limit) {
                out.report.ignored.push((FindingKind::Service, name));
                return;
            }
            let reason = status["reason"].as_str().unwrap_or("Error");
            out.add(
                FindingKind::Service,
                name,
                Severity::Warning,
                reason,
                created,
            );
        }
        "Pending" => {
            let limit = chrono::Duration::minutes(options.pending_minutes);
            if created.is_some_and(|at| out.now - at > limit) {
                let why = condition(pod, "PodScheduled").and_then(|c| c["reason"].as_str());
                let detail = match why {
                    Some(why) => format!("Pending: {why}"),
                    None => "Pending".to_string(),
                };
                out.add(
                    FindingKind::Service,
                    name,
                    Severity::Failed,
                    detail,
                    created,
                );
            }
        }
        "Unknown" => {
            let detail = "state unknown";
            out.add(
                FindingKind::Service,
                name,
                Severity::Failed,
                detail,
                ready_since,
            );
        }
        _ => {}
    }
}

fn workload(out: &mut Collector, item: &Value, kind: &str, options: &Options) {
    let meta = &item["metadata"];
    let namespace = meta["namespace"].as_str().unwrap_or("");
    if options.excluded(namespace) {
        return;
    }
    let status = &item["status"];
    // Fields that are zero are left out.
    let count = |value: &Value| value.as_u64().unwrap_or(0);
    let (wanted, available) = if kind == "daemonsets" {
        (
            count(&status["desiredNumberScheduled"]),
            count(&status["numberAvailable"]),
        )
    } else {
        (
            item["spec"]["replicas"].as_u64().unwrap_or(1),
            count(&status["availableReplicas"]),
        )
    };
    // Scaled to nothing on purpose.
    if wanted == 0 {
        return;
    }
    let severity = if available >= wanted {
        Severity::Ok
    } else if available == 0 {
        Severity::Failed
    } else {
        Severity::Warning
    };
    let what = kind.trim_end_matches('s');
    let name = format!("{namespace}/{}", meta["name"].as_str().unwrap_or("?"));
    let detail = format!("{what}: {available} of {wanted} available");
    out.add(FindingKind::Service, name, severity, detail, None);
}

fn volume(out: &mut Collector, item: &Value, options: &Options) {
    let status = &item["status"];
    let claim = &status["kubernetesStatus"];
    let namespace = claim["namespace"].as_str().unwrap_or("");
    if options.excluded(namespace) {
        return;
    }
    let name = match claim["pvcName"].as_str().filter(|n| !n.is_empty()) {
        Some(pvc) => format!("{namespace}/{pvc}"),
        None => item["metadata"]["name"].as_str().unwrap_or("?").to_string(),
    };
    let robustness = status["robustness"].as_str().unwrap_or("unknown");
    let state = status["state"].as_str().unwrap_or("unknown");
    let severity = match robustness {
        "healthy" => Severity::Ok,
        "faulted" => Severity::Failed,
        "degraded" => Severity::Warning,
        // A detached volume has no health to report.
        _ if state == "detached" => return,
        _ => Severity::Warning,
    };
    let detail = format!("volume {robustness}, {state}");
    out.add(FindingKind::Storage, name, severity, detail, None);
}
