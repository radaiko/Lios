//! Infrastructure against mock APIs. Every host, guest, pool and address is invented.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::infra::InfraService;
use lios_server::infra_config::{CheckDefault, InCluster, InfraDefaults};
use lios_server::store::Store;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";
const SECRET: &str = "lios@pve!reader=11111111-secret";
const TZ: Tz = chrono_tz::Europe::Vienna;

/// A mock API: path (with query, when given so) to status and body.
#[derive(Default)]
struct Mock {
    routes: HashMap<String, (u16, Value)>,
    /// Paths that never answer in time.
    slow: Vec<String>,
    /// `(method, path, authorization)` of every request.
    seen: Vec<(Method, String, String)>,
}

#[derive(Clone, Default)]
struct Server {
    url: String,
    mock: Arc<Mutex<Mock>>,
}

impl Server {
    fn set(&self, path: &str, body: Value) {
        self.status(path, 200, body);
    }

    fn status(&self, path: &str, status: u16, body: Value) {
        let mut mock = self.mock.lock().unwrap();
        mock.routes.insert(path.to_string(), (status, body));
    }

    fn slow(&self, path: &str) {
        self.mock.lock().unwrap().slow.push(path.to_string());
    }

    fn seen(&self) -> Vec<(Method, String, String)> {
        self.mock.lock().unwrap().seen.clone()
    }
}

async fn answer(
    State(mock): State<Arc<Mutex<Mock>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let full = uri.path_and_query().unwrap().as_str().to_string();
    let (slow, found) = {
        let mut mock = mock.lock().unwrap();
        mock.seen.push((method, full.clone(), auth));
        let found = mock
            .routes
            .get(&full)
            .or_else(|| mock.routes.get(uri.path()))
            .cloned();
        (mock.slow.iter().any(|p| p == uri.path()), found)
    };
    if slow {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    match found {
        Some((status, body)) => {
            (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn server() -> Server {
    let mock = Arc::new(Mutex::new(Mock::default()));
    let app = Router::new().fallback(answer).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Server { url, mock }
}

/// An address nothing listens on.
fn closed() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

struct Lios {
    app: Router,
    infra: Arc<InfraService>,
    dir: PathBuf,
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lios-infra-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn lios(tag: &str, infra: InfraDefaults) -> Lios {
    let dir = temp_dir(tag);
    let defaults = ConnectorDefaults {
        openrouter_api_key: None,
        openrouter_management_key: None,
        openrouter_base_url: None,
        litellm_base_url: None,
        litellm_api_key: None,
        claude: ClaudeConnector::new(ClaudeCli::new(dir.join("claude"), dir.join("config"))),
        codex_store: CodexAuthStore::new(dir.join("codex-auth.json")),
        codex_endpoints: CodexEndpoints::default(),
        mail_url: None,
        mail_token: None,
        mail_accounts: Vec::new(),
        ai_base_url: None,
        ai_key: None,
        ai_model: None,
        ha_instances: Vec::new(),
        caldav_url: None,
        caldav_username: None,
        caldav_password: None,
        news_prompt: None,
        news_feeds: Vec::new(),
        paperless_url: None,
        paperless_token: None,
        paperless_web_url: None,
        documents_prompt: None,
        infra,
    };
    let registry = Arc::new(Registry::load(dir.join("settings.json"), defaults).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let infra = Arc::new(InfraService::new(registry.clone(), store.clone(), TZ));
    let state = AppState::new(store, TOKEN.to_string(), Duration::from_secs(1800), TZ)
        .with_registry(registry)
        .with_infra(infra.clone());
    Lios {
        app: router(state),
        infra,
        dir,
    }
}

impl Lios {
    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn put(&self, id: &str, body: Value) -> (StatusCode, Value) {
        self.send("PUT", &format!("/v1/connectors/{id}"), Some(body))
            .await
    }

    async fn overview(&self) -> Value {
        let (status, body) = self.send("GET", "/v1/infrastructure", None).await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn poll(&self, id: &str) -> Value {
        self.infra.poll(id, Utc::now()).await;
        self.overview().await
    }
}

fn source<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap()
}

/// `(severity, detail)` of the finding with this name, problem or healthy.
fn finding(body: &Value, name: &str) -> Option<(String, String)> {
    ["problems", "healthy"]
        .iter()
        .flat_map(|key| body[*key].as_array().unwrap())
        .find(|f| f["name"] == name)
        .map(|f| {
            (
                f["severity"].as_str().unwrap().to_string(),
                f["detail"].as_str().unwrap().to_string(),
            )
        })
}

#[track_caller]
fn assert_finding(body: &Value, name: &str, severity: &str, detail: &str) {
    let found = finding(body, name).unwrap_or_else(|| panic!("no finding {name}: {body:#}"));
    assert_eq!(found.0, severity, "{name}: {}", found.1);
    assert!(found.1.contains(detail), "{name}: {}", found.1);
}

fn defaults(values: &[(&'static str, &'static str, &str)]) -> InfraDefaults {
    InfraDefaults {
        values: values
            .iter()
            .map(|(id, key, value)| ((*id, *key), value.to_string()))
            .collect(),
        ..Default::default()
    }
}

fn only_gets(server: &Server, authorization: &str) {
    let seen = server.seen();
    assert!(!seen.is_empty());
    for (method, path, auth) in seen {
        assert_eq!(method, Method::GET, "{path}");
        assert_eq!(auth, authorization, "{path}");
    }
}

#[tokio::test]
async fn nothing_set_up_is_not_green() {
    let lios = lios("empty", InfraDefaults::default());
    let body = lios.overview().await;
    for source in body["sources"].as_array().unwrap() {
        assert_eq!(source["status"], "not_configured", "{source}");
    }
    assert_eq!(body["counts"]["configured"], 0);
    let (_, list) = lios.send("GET", "/v1/connectors", None).await;
    let infra: Vec<&str> = list["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["group"] == "Infrastructure")
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(infra, ["checks", "proxmox", "pbs", "k3s", "truenas"]);
}

#[tokio::test]
async fn service_checks_report_status_keyword_and_timeout() {
    let web = server().await;
    web.set("/ok", json!({ "state": "all good" }));
    web.status("/broken", 503, json!({}));
    web.status("/moved", 302, json!({}));
    web.set("/slow", json!({}));
    web.slow("/slow");
    let mut infra = InfraDefaults::default();
    infra.checks.push(CheckDefault {
        name: "wiki".to_string(),
        values: [("url", format!("{}/ok", web.url))].into(),
    });
    let lios = lios("checks", infra);
    let url = |path: &str| format!("{}{path}", web.url);
    let change = json!({ "instances": {
        "keyword": { "values": { "url": url("/ok"), "keyword": "all good" } },
        "missing word": { "values": { "url": url("/ok"), "keyword": "nope" } },
        "broken": { "values": { "url": url("/broken") } },
        "expected 503": { "values": { "url": url("/broken"), "status": "500-599" } },
        "redirect": { "values": { "url": url("/moved"), "status": "302" } },
        "slow": { "values": { "url": url("/slow"), "timeout_secs": "1" } },
        "gone": { "values": { "url": closed() } },
        "no address": {},
    } });
    let (status, connector) = lios.put("checks", change).await;
    assert_eq!(status, StatusCode::OK, "{connector}");
    assert_eq!(connector["instances"].as_array().unwrap().len(), 9);

    let body = lios.poll("checks").await;
    assert_eq!(source(&body, "checks")["status"], "ok");
    assert_finding(&body, "wiki", "ok", "HTTP 200");
    assert_finding(&body, "keyword", "ok", "HTTP 200");
    assert_finding(&body, "missing word", "failed", "expected text is missing");
    assert_finding(&body, "broken", "failed", "HTTP 503");
    assert_finding(&body, "expected 503", "ok", "HTTP 503");
    assert_finding(&body, "redirect", "ok", "HTTP 302");
    assert_finding(&body, "slow", "failed", "timed out after 1 s");
    assert_finding(&body, "gone", "failed", "no connection");
    assert_finding(&body, "no address", "failed", "no usable URL");
    assert_eq!(body["counts"]["failed"], 5);
    assert!(body["healthy"][0]["latency_ms"].is_u64());
    // An address is never part of what is reported.
    assert!(!body.to_string().contains("127.0.0.1"));
    assert_eq!(body["daily"][0]["failed"], 5);

    // Switched off and removed checks are gone at once; history of the day stays.
    let change = json!({ "instances": { "broken": { "enabled": false }, "gone": null } });
    assert_eq!(lios.put("checks", change).await.0, StatusCode::OK);
    let body = lios.overview().await;
    assert!(finding(&body, "broken").is_none());
    assert!(finding(&body, "gone").is_none());
    assert_eq!(body["daily"][0]["failed"], 5);

    for bad in [
        json!({ "status": "abc" }),
        json!({ "status": "299-200" }),
        json!({ "timeout_secs": "0" }),
        json!({ "timeout_secs": "31" }),
        json!({ "insecure": "yes" }),
        json!({ "url": "ftp://files.invalid" }),
    ] {
        let change = json!({ "instances": { "wiki": { "values": bad } } });
        assert_eq!(lios.put("checks", change).await.0, StatusCode::BAD_REQUEST);
    }
}

async fn proxmox() -> Server {
    let pve = server().await;
    let node = |name: &str, status: &str, mem: u64| {
        json!({ "node": name, "status": status, "cpu": 0.12, "mem": mem, "maxmem": 100,
                "disk": 40, "maxdisk": 100 })
    };
    pve.set(
        "/api2/json/nodes",
        json!({ "data": [node("alder", "online", 50), node("birch", "offline", 0)] }),
    );
    pve.set(
        "/api2/json/access/permissions",
        json!({ "data": { "/": { "Sys.Audit": 1, "VM.Audit": 1 } } }),
    );
    pve.set(
        "/api2/json/nodes/alder/qemu",
        json!({ "data": [
            { "vmid": 101, "name": "atlas", "status": "running" },
            { "vmid": 102, "name": "boreas", "status": "stopped" },
            { "vmid": 103, "name": "sandbox", "status": "stopped" },
            { "vmid": 900, "name": "golden", "status": "stopped", "template": 1 },
        ] }),
    );
    pve.set(
        "/api2/json/nodes/alder/lxc",
        json!({ "data": [{ "vmid": "201", "name": "ceres", "status": "stopped" }] }),
    );
    for (path, onboot) in [
        ("qemu/101", 1),
        ("qemu/102", 1),
        ("qemu/103", 0),
        ("lxc/201", 1),
    ] {
        pve.set(
            &format!("/api2/json/nodes/alder/{path}/config"),
            json!({ "data": { "onboot": onboot } }),
        );
    }
    pve
}

#[tokio::test]
async fn proxmox_reports_nodes_and_the_guests_meant_to_run() {
    let pve = proxmox().await;
    let lios = lios(
        "pve",
        defaults(&[("proxmox", "url", &pve.url), ("proxmox", "token", SECRET)]),
    );
    let body = lios.poll("proxmox").await;
    assert_eq!(source(&body, "proxmox")["status"], "ok", "{body:#}");
    assert_finding(&body, "alder", "ok", "RAM 50 %");
    assert_finding(&body, "birch", "failed", "offline");
    assert_finding(&body, "atlas (101)", "ok", "running");
    assert_finding(&body, "boreas (102)", "failed", "VM on alder: stopped");
    assert_finding(&body, "ceres (201)", "failed", "container on alder");
    assert!(finding(&body, "sandbox (103)").is_none());
    assert!(finding(&body, "golden (900)").is_none());
    only_gets(&pve, &format!("PVEAPIToken={SECRET}"));
    let first = body["problems"][0]["since"].clone();
    assert!(first.is_string());

    // The threshold from the app applies at once, and a problem keeps its date.
    let change = json!({ "values": { "threshold_percent": "45" } });
    assert_eq!(lios.put("proxmox", change).await.0, StatusCode::OK);
    let body = lios.overview().await;
    assert_finding(&body, "alder", "warning", "RAM 50 %");
    assert_eq!(body["problems"][0]["since"], first);
}

#[tokio::test]
async fn an_incomplete_read_is_failed_and_keeps_what_it_could_not_see() {
    let pve = proxmox().await;
    let lios = lios(
        "pve-part",
        defaults(&[("proxmox", "url", &pve.url), ("proxmox", "token", SECRET)]),
    );
    lios.poll("proxmox").await;
    pve.status("/api2/json/nodes/alder/qemu", 500, json!({}));
    let body = lios.poll("proxmox").await;
    let source_body = source(&body, "proxmox");
    assert_eq!(source_body["status"], "failed");
    assert!(source_body["error"]
        .as_str()
        .unwrap()
        .contains("alder: qemu guests: HTTP 500"));
    assert_finding(&body, "boreas (102)", "failed", "stopped");
    assert_eq!(body["counts"]["unreached"], 1);
    assert_eq!(body["counts"]["ok"], 0);

    // A token that may not see guests gets empty lists: said, not believed.
    pve.set(
        "/api2/json/access/permissions",
        json!({ "data": { "/": { "Sys.Audit": 1 } } }),
    );
    let body = lios.poll("proxmox").await;
    assert!(source(&body, "proxmox")["error"]
        .as_str()
        .unwrap()
        .contains("lacks VM.Audit"));
}

#[tokio::test]
async fn failures_are_reported_and_hide_nothing() {
    let pve = server().await;
    pve.status("/api2/json/nodes", 401, json!({ "leak": "body" }));
    let nas = closed();
    let web = server().await;
    web.status("/", 500, json!({}));
    let mut infra = defaults(&[
        ("proxmox", "url", &pve.url),
        ("proxmox", "token", SECRET),
        ("truenas", "url", &nas),
        ("truenas", "api_key", "nas-secret-key"),
    ]);
    infra.checks.push(CheckDefault {
        name: "web".to_string(),
        values: [("url", web.url.clone())].into(),
    });
    let lios = lios("failures", infra);
    assert_eq!(
        source(&lios.overview().await, "proxmox")["status"],
        "pending"
    );
    for id in ["proxmox", "truenas", "checks"] {
        lios.poll(id).await;
    }
    let body = lios.overview().await;
    assert_eq!(source(&body, "proxmox")["status"], "not_connected");
    assert_eq!(source(&body, "truenas")["status"], "failed");
    assert_eq!(source(&body, "truenas")["error"], "pools: no connection");
    assert_eq!(source(&body, "checks")["status"], "ok");
    assert_finding(&body, "web", "failed", "HTTP 500");
    assert_eq!(body["counts"]["unreached"], 2);
    assert_eq!(body["counts"]["configured"], 3);
    let text = body.to_string();
    for secret in [SECRET, "nas-secret-key", "leak", "127.0.0.1"] {
        assert!(!text.contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn a_hanging_source_holds_no_other_back() {
    let pve = server().await;
    pve.slow("/api2/json/nodes");
    let web = server().await;
    web.set("/", json!({}));
    let mut infra = defaults(&[("proxmox", "url", &pve.url), ("proxmox", "token", SECRET)]);
    infra.checks.push(CheckDefault {
        name: "web".to_string(),
        values: [("url", web.url.clone())].into(),
    });
    let lios = lios("hanging", infra);
    let slow = lios.infra.clone();
    let hanging = tokio::spawn(async move { slow.poll("proxmox", Utc::now()).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let body = tokio::time::timeout(Duration::from_secs(5), lios.poll("checks"))
        .await
        .expect("checks must not wait for Proxmox");
    assert_finding(&body, "web", "ok", "HTTP 200");
    assert_eq!(source(&body, "proxmox")["status"], "pending");
    hanging.abort();
}

#[tokio::test]
async fn pbs_reports_overdue_backups_failed_tasks_and_full_datastores() {
    let pbs = server().await;
    let now = Utc::now().timestamp();
    let day = 86_400;
    pbs.set(
        "/api2/json/status/datastore-usage",
        json!({ "data": [
            { "store": "vault", "total": 100, "used": 95 },
            { "store": "offsite", "error": "unable to open chunk store" },
        ] }),
    );
    pbs.set(
        "/api2/json/admin/datastore/vault/namespace",
        json!({ "data": [{ "ns": "" }, { "ns": "lab" }] }),
    );
    pbs.set(
        "/api2/json/admin/datastore/vault/groups",
        json!({ "data": [
            { "backup-type": "vm", "backup-id": "101", "last-backup": now - day,
              "comment": "atlas" },
            { "backup-type": "ct", "backup-id": "201", "last-backup": now - 12 * day },
        ] }),
    );
    pbs.set(
        "/api2/json/admin/datastore/vault/groups?ns=lab",
        json!({ "data": [{ "backup-type": "vm", "backup-id": "301", "last-backup": now - 3 * day }] }),
    );
    pbs.set(
        "/api2/json/access/permissions",
        json!({ "data": { "/": { "Sys.Audit": 1 } } }),
    );
    pbs.set(
        "/api2/json/nodes/localhost/tasks",
        json!({ "data": [
            { "worker_type": "verify", "worker_id": "vault", "status": "verification failed",
              "starttime": now - day },
            { "worker_type": "prune", "worker_id": "vault", "status": "WARNINGS: 1",
              "starttime": now - day },
        ] }),
    );
    let lios = lios(
        "pbs",
        defaults(&[("pbs", "url", &pbs.url), ("pbs", "token", "a@pbs!b:secret")]),
    );
    let body = lios.poll("pbs").await;
    assert_eq!(source(&body, "pbs")["status"], "ok", "{body:#}");
    assert_finding(&body, "vault", "warning", "95 % used");
    assert_finding(&body, "offsite", "failed", "not available");
    assert_finding(&body, "atlas (vault:vm/101)", "ok", "last backup");
    assert_finding(
        &body,
        "vault:ct/201",
        "failed",
        "overdue: last backup 12 days ago",
    );
    assert_finding(&body, "vault:lab/vm/301", "ok", "last backup");
    assert_finding(&body, "verify vault", "failed", "verification failed");
    assert_finding(&body, "prune vault", "warning", "WARNINGS: 1");
    only_gets(&pbs, "PBSAPIToken=a@pbs!b:secret");

    let change = json!({ "values": { "max_age_days": "2", "threshold_percent": "96" } });
    assert_eq!(lios.put("pbs", change).await.0, StatusCode::OK);
    let body = lios.overview().await;
    assert_finding(&body, "vault", "ok", "95 % used");
    assert_finding(&body, "vault:lab/vm/301", "failed", "overdue");

    // Without the right to see tasks the list is empty, which proves nothing.
    pbs.set("/api2/json/access/permissions", json!({ "data": {} }));
    let body = lios.poll("pbs").await;
    assert_eq!(source(&body, "pbs")["status"], "failed");
}

#[tokio::test]
async fn pbs_leaves_out_excluded_backup_groups() {
    let pbs = server().await;
    let old = Utc::now().timestamp() - 30 * 86_400;
    let group =
        |kind: &str, id: &str| json!({ "backup-type": kind, "backup-id": id, "last-backup": old });
    pbs.set(
        "/api2/json/status/datastore-usage",
        json!({ "data": [
            { "store": "vault", "total": 100, "used": 95 },
            { "store": "spare", "total": 100, "used": 10 },
        ] }),
    );
    pbs.set(
        "/api2/json/admin/datastore/vault/groups",
        json!({ "data": [group("vm", "101"), group("ct", "101"), group("vm", "102"),
                         group("vm", "103")] }),
    );
    pbs.set(
        "/api2/json/admin/datastore/spare/groups",
        json!({ "data": [group("vm", "102"), group("vm", "103")] }),
    );
    pbs.set(
        "/api2/json/access/permissions",
        json!({ "data": { "/": { "Sys.Audit": 1 } } }),
    );
    pbs.set(
        "/api2/json/nodes/localhost/tasks",
        json!({ "data": [{ "worker_type": "backup", "worker_id": "vault:vm/101",
                           "status": "failed", "starttime": old }] }),
    );
    let lios = lios(
        "pbs-exclude",
        defaults(&[("pbs", "url", &pbs.url), ("pbs", "token", "a@pbs!b:secret")]),
    );
    let body = lios.poll("pbs").await;
    assert_finding(&body, "vault:vm/101", "failed", "overdue");

    // By kind and id, and for one datastore only.
    let change = json!({ "values": { "exclude": "vm/101\nvault:vm/102, VM/103" } });
    assert_eq!(lios.put("pbs", change).await.0, StatusCode::OK);
    let body = lios.poll("pbs").await;
    assert!(finding(&body, "vault:vm/101").is_none(), "{body:#}");
    assert!(finding(&body, "vault:vm/102").is_none());
    for kept in [
        "vault:ct/101",
        "spare:vm/102",
        "vault:vm/103",
        "spare:vm/103",
    ] {
        assert_finding(&body, kept, "failed", "overdue");
    }
    assert_finding(&body, "vault", "warning", "95 % used");
    assert_finding(&body, "backup vault:vm/101", "failed", "task: failed");

    // By id alone. With everything left out the groups are still visible.
    let change = json!({ "values": { "exclude": "101 102 spare:vm/103 vault:103" } });
    assert_eq!(lios.put("pbs", change).await.0, StatusCode::OK);
    let body = lios.poll("pbs").await;
    assert_eq!(source(&body, "pbs")["status"], "ok", "{body:#}");
    for gone in [
        "vault:ct/101",
        "spare:vm/102",
        "vault:vm/103",
        "spare:vm/103",
    ] {
        assert!(finding(&body, gone).is_none(), "{gone}");
    }

    // A read that misses something keeps earlier problems, but not of a group left out.
    assert_eq!(
        lios.put("pbs", json!({ "values": { "exclude": null } }))
            .await
            .0,
        StatusCode::OK
    );
    assert_finding(&lios.poll("pbs").await, "vault:vm/101", "failed", "overdue");
    pbs.set("/api2/json/access/permissions", json!({ "data": {} }));
    let change = json!({ "values": { "exclude": "vm/101" } });
    assert_eq!(lios.put("pbs", change).await.0, StatusCode::OK);
    let body = lios.poll("pbs").await;
    assert_eq!(source(&body, "pbs")["status"], "failed");
    assert!(finding(&body, "vault:vm/101").is_none(), "{body:#}");
}

async fn cluster() -> Server {
    let k8s = server().await;
    let ready = |status: &str| {
        json!([{ "type": "Ready", "status": status,
                 "lastTransitionTime": "2026-01-02T03:04:05Z" }])
    };
    k8s.set(
        "/api/v1/nodes",
        json!({ "items": [
            { "metadata": { "name": "oak" }, "status": { "conditions": ready("True") } },
            { "metadata": { "name": "elm" }, "status": { "conditions": ready("Unknown") } },
        ] }),
    );
    let pod = |namespace: &str, name: &str, phase: &str, containers: Value| {
        json!({ "metadata": { "namespace": namespace, "name": name,
                              "creationTimestamp": "2026-01-02T03:04:05Z" },
                "status": { "phase": phase, "containerStatuses": containers } })
    };
    let waiting = |reason: &str| json!([{ "state": { "waiting": { "reason": reason } } }]);
    k8s.set(
        "/api/v1/pods",
        json!({ "items": [
            pod("shop", "cart", "Running", waiting("CrashLoopBackOff")),
            pod("shop", "search", "Pending", waiting("ImagePullBackOff")),
            pod("shop", "queue", "Pending", json!([])),
            pod("shop", "crashed", "Running",
                json!([{ "state": { "terminated": { "exitCode": 1, "reason": "Error" } } }])),
            pod("shop", "done", "Succeeded", json!([])),
            pod("shop", "fine", "Running", json!([{ "state": { "running": {} } }])),
            pod("scratch", "noisy", "Running", waiting("CrashLoopBackOff")),
        ] }),
    );
    let workload = |namespace: &str, name: &str, wanted: u32, available: Option<u32>| {
        let mut status = json!({});
        if let Some(n) = available {
            status["availableReplicas"] = json!(n);
        }
        json!({ "metadata": { "namespace": namespace, "name": name },
                "spec": { "replicas": wanted }, "status": status })
    };
    k8s.set(
        "/apis/apps/v1/deployments",
        json!({ "items": [
            workload("shop", "web", 3, Some(3)),
            workload("shop", "api", 3, Some(1)),
            workload("shop", "worker", 1, None),
            workload("shop", "paused", 0, None),
            workload("scratch", "toy", 1, None),
        ] }),
    );
    k8s.set("/apis/apps/v1/statefulsets", json!({ "items": [] }));
    k8s.set(
        "/apis/apps/v1/daemonsets",
        json!({ "items": [{ "metadata": { "namespace": "infra", "name": "logs" },
                            "status": { "desiredNumberScheduled": 2, "numberAvailable": 2 } }] }),
    );
    let volume = |pvc: &str, robustness: &str, state: &str| {
        json!({ "metadata": { "name": format!("pvc-{pvc}") },
                "status": { "robustness": robustness, "state": state,
                            "kubernetesStatus": { "namespace": "shop", "pvcName": pvc } } })
    };
    k8s.set(
        "/apis/longhorn.io/v1beta2/volumes",
        json!({ "items": [
            volume("orders", "healthy", "attached"),
            volume("media", "degraded", "attached"),
            volume("archive", "faulted", "detached"),
            volume("spare", "unknown", "detached"),
        ] }),
    );
    k8s
}

#[tokio::test]
async fn k3s_reports_nodes_pods_workloads_and_volumes() {
    let k8s = cluster().await;
    let lios = lios(
        "k3s",
        defaults(&[
            ("k3s", "url", &k8s.url),
            ("k3s", "token", "sa-secret"),
            ("k3s", "exclude_namespaces", "scratch, other"),
        ]),
    );
    let body = lios.poll("k3s").await;
    assert_eq!(source(&body, "k3s")["status"], "ok", "{body:#}");
    assert_finding(&body, "oak", "ok", "Ready");
    assert_finding(&body, "elm", "failed", "NotReady");
    assert_finding(&body, "shop/cart", "failed", "CrashLoopBackOff");
    assert_finding(&body, "shop/search", "failed", "ImagePullBackOff");
    assert_finding(&body, "shop/queue", "failed", "Pending");
    assert_finding(&body, "shop/crashed", "failed", "Error");
    assert_finding(&body, "shop/api", "warning", "1 of 3 available");
    assert_finding(&body, "shop/worker", "failed", "0 of 1 available");
    assert_finding(&body, "shop/web", "ok", "3 of 3");
    assert_finding(&body, "infra/logs", "ok", "2 of 2");
    assert_finding(&body, "shop/orders", "ok", "healthy");
    assert_finding(&body, "shop/media", "warning", "degraded");
    assert_finding(&body, "shop/archive", "failed", "faulted");
    for absent in [
        "shop/done",
        "shop/fine",
        "shop/paused",
        "shop/spare",
        "scratch/noisy",
        "scratch/toy",
    ] {
        assert!(finding(&body, absent).is_none(), "{absent}");
    }
    only_gets(&k8s, "Bearer sa-secret");

    // No Longhorn is fine; being refused the nodes is not.
    k8s.status("/apis/longhorn.io/v1beta2/volumes", 404, json!({}));
    assert_eq!(source(&lios.poll("k3s").await, "k3s")["status"], "ok");
    k8s.status("/api/v1/nodes", 403, json!({}));
    let body = lios.poll("k3s").await;
    assert_eq!(source(&body, "k3s")["status"], "failed");
    assert_finding(&body, "elm", "failed", "NotReady");
    assert_finding(&body, "shop/cart", "failed", "CrashLoopBackOff");

    // What the read could see is current: a pod that is gone is gone.
    k8s.set("/api/v1/pods", json!({ "items": [] }));
    let body = lios.poll("k3s").await;
    assert!(finding(&body, "shop/cart").is_none());
    assert_finding(&body, "elm", "failed", "NotReady");
}

#[tokio::test]
async fn k3s_leaves_out_old_failed_pods_of_jobs() {
    let k8s = cluster().await;
    let pod = |name: &str, hours: i64, owner: Option<&str>| {
        let created = (Utc::now() - chrono::Duration::hours(hours)).to_rfc3339();
        let mut pod = json!({ "metadata": { "namespace": "shop", "name": name,
                                            "creationTimestamp": created },
                              "status": { "phase": "Failed" } });
        if let Some(kind) = owner {
            pod["metadata"]["ownerReferences"] = json!([{ "kind": kind, "name": "sync" }]);
        }
        pod
    };
    k8s.set(
        "/api/v1/pods",
        json!({ "items": [
            pod("old-job", 48, Some("Job")),
            pod("new-job", 2, Some("Job")),
            pod("old-bare", 48, None),
            pod("old-replica", 48, Some("ReplicaSet")),
        ] }),
    );
    let lios = lios(
        "k3s-jobs",
        defaults(&[("k3s", "url", &k8s.url), ("k3s", "token", "sa-secret")]),
    );
    let body = lios.poll("k3s").await;
    assert!(finding(&body, "shop/old-job").is_none(), "{body:#}");
    for kept in ["shop/new-job", "shop/old-bare", "shop/old-replica"] {
        assert_finding(&body, kept, "warning", "Error");
    }

    let change = json!({ "values": { "failed_job_pod_hours": "72" } });
    assert_eq!(lios.put("k3s", change).await.0, StatusCode::OK);
    assert_finding(&lios.poll("k3s").await, "shop/old-job", "warning", "Error");

    // A read that misses something keeps earlier problems, but not of a pod left out.
    k8s.status("/api/v1/nodes", 403, json!({}));
    k8s.status("/apis/apps/v1/deployments", 500, json!({}));
    let change = json!({ "values": { "failed_job_pod_hours": "1" } });
    assert_eq!(lios.put("k3s", change).await.0, StatusCode::OK);
    let body = lios.poll("k3s").await;
    assert_eq!(source(&body, "k3s")["status"], "failed");
    assert!(finding(&body, "shop/old-job").is_none(), "{body:#}");
    assert!(finding(&body, "shop/new-job").is_none());
    assert_finding(&body, "shop/old-bare", "warning", "Error");

    let change = json!({ "values": { "failed_job_pod_hours": "8761" } });
    assert_eq!(lios.put("k3s", change).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn k3s_inside_the_cluster_keeps_its_token_there() {
    let k8s = cluster().await;
    let dir = temp_dir("account");
    std::fs::write(dir.join("token"), "cluster-secret\n").unwrap();
    let infra = InfraDefaults {
        in_cluster: Some(InCluster {
            url: k8s.url.clone(),
            token_path: dir.join("token"),
            ca_path: dir.join("no-ca"),
        }),
        ..Default::default()
    };
    let lios = lios("in-cluster", infra);
    assert_eq!(source(&lios.poll("k3s").await, "k3s")["status"], "ok");
    only_gets(&k8s, "Bearer cluster-secret");

    let elsewhere = server().await;
    let change = json!({ "values": { "url": elsewhere.url } });
    assert_eq!(lios.put("k3s", change).await.0, StatusCode::OK);
    let body = lios.poll("k3s").await;
    assert_eq!(source(&body, "k3s")["status"], "not_connected");
    assert!(finding(&body, "elm").is_none());
    assert!(elsewhere.seen().is_empty());
}

/// A mock TrueNAS: JSON-RPC over a WebSocket at `/api/current`. A method without an
/// answer does not exist, as on the real one.
#[derive(Default)]
struct NasMock {
    /// Method to `result` or `error`.
    answers: HashMap<String, Result<Value, Value>>,
    /// `(method, params)` of every call.
    calls: Vec<(String, Value)>,
    /// The `Authorization` header of every handshake.
    handshakes: Vec<Option<String>>,
    /// Errors are sent with a null id, as for a request that cannot be read.
    no_error_id: bool,
}

#[derive(Clone)]
struct Nas {
    url: String,
    mock: Arc<Mutex<NasMock>>,
}

impl Nas {
    fn set(&self, method: &str, answer: Result<Value, Value>) {
        let mut mock = self.mock.lock().unwrap();
        mock.answers.insert(method.to_string(), answer);
    }

    fn remove(&self, method: &str) {
        self.mock.lock().unwrap().answers.remove(method);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut self.mock.lock().unwrap().calls)
    }
}

async fn nas() -> Nas {
    let mock = Arc::new(Mutex::new(NasMock::default()));
    let app = Router::new()
        .route("/api/current", get(upgrade))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let nas = Nas { url, mock };
    nas.set("auth.login_with_api_key", Ok(json!(true)));
    nas
}

async fn upgrade(
    State(mock): State<Arc<Mutex<NasMock>>>,
    headers: HeaderMap,
    socket: WebSocketUpgrade,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    mock.lock().unwrap().handshakes.push(auth);
    socket.on_upgrade(move |socket| rpc(mock, socket))
}

async fn rpc(mock: Arc<Mutex<NasMock>>, mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(request["jsonrpc"], "2.0");
        let method = request["method"].as_str().unwrap().to_string();
        let (answer, no_error_id) = {
            let mut mock = mock.lock().unwrap();
            mock.calls.push((method.clone(), request["params"].clone()));
            (mock.answers.get(&method).cloned(), mock.no_error_id)
        };
        let (key, value) = match answer {
            Some(Ok(result)) => ("result", result),
            Some(Err(error)) => ("error", error),
            None => (
                "error",
                json!({ "code": -32601, "message": "Method does not exist" }),
            ),
        };
        let mut reply = json!({ "jsonrpc": "2.0", "id": request["id"] });
        reply[key] = value;
        if key == "error" && no_error_id {
            reply["id"] = Value::Null;
        }
        // A notification first: it is not the answer.
        let notice = json!({ "jsonrpc": "2.0", "method": "collection_update", "params": {} });
        for message in [notice, reply] {
            if socket
                .send(Message::Text(message.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// A refused method call, as TrueNAS words it.
fn call_error(errname: &str) -> Value {
    json!({ "code": -32001, "message": "Method call error",
            "data": { "errname": errname, "reason": "leaky reason" } })
}

#[tokio::test]
async fn truenas_reports_pools_disks_alerts_and_smart() {
    let nas = nas().await;
    let disk = |name: &str, status: &str, errors: u32| {
        json!({ "type": "DISK", "disk": name, "status": status, "children": [],
                "stats": { "read_errors": errors, "write_errors": 0, "checksum_errors": 0 } })
    };
    nas.set(
        "pool.query",
        Ok(json!([
            { "name": "tank", "status": "DEGRADED", "healthy": false, "warning": false,
              "size": 100, "allocated": 40,
              "topology": {
                "data": [{ "type": "MIRROR", "status": "DEGRADED",
                           "children": [disk("sda", "ONLINE", 0), disk("sdb", "FAULTED", 0)] }],
                "spare": [disk("sdz", "AVAIL", 0)] } },
            { "name": "fast", "status": "ONLINE", "healthy": true, "warning": false,
              "size": 100, "allocated": 93,
              "topology": { "data": [disk("sdc", "ONLINE", 4)] } },
        ])),
    );
    nas.set(
        "alert.list",
        Ok(json!([
            { "klass": "SMARTFailed", "level": "CRITICAL", "dismissed": false,
              "formatted": "Disk <b>sdb</b> has errors.", "datetime": { "$date": 1_767_323_045_000_i64 } },
            { "klass": "ScrubPaused", "level": "WARNING", "dismissed": false,
              "formatted": "A scrub is paused." },
            { "klass": "Updated", "level": "INFO", "dismissed": false, "formatted": "Updated." },
            { "klass": "Old", "level": "CRITICAL", "dismissed": true, "formatted": "Old." },
        ])),
    );
    nas.set(
        "smart.test.results",
        Ok(json!([
            { "disk": "sda", "tests": [{ "status": "SUCCESS" }, { "status": "FAILED" }] },
            { "disk": "sdb", "tests": [{ "status": "FAILED", "status_verbose": "read failure" }] },
        ])),
    );
    let lios = lios(
        "nas",
        defaults(&[
            ("truenas", "url", &nas.url),
            ("truenas", "api_key", "nas-key"),
        ]),
    );
    let body = lios.poll("truenas").await;
    assert_eq!(source(&body, "truenas")["status"], "ok", "{body:#}");
    assert_finding(&body, "tank", "failed", "DEGRADED, 40 % used");
    assert_finding(&body, "fast", "warning", "93 % used");
    assert_finding(&body, "sda", "ok", "ONLINE in tank");
    assert_finding(&body, "sdb", "failed", "FAULTED in tank");
    assert_finding(&body, "sdc", "warning", "4 errors");
    assert_finding(
        &body,
        "Alert: SMARTFailed",
        "failed",
        "Disk sdb has errors.",
    );
    assert_finding(&body, "Alert: ScrubPaused", "warning", "paused");
    assert_finding(&body, "SMART sdb", "failed", "read failure");
    for absent in ["sdz", "Alert: Updated", "Alert: Old", "SMART sda"] {
        assert!(finding(&body, absent).is_none(), "{absent}");
    }
    let calls = nas.calls();
    assert_eq!(
        calls[0],
        ("auth.login_with_api_key".to_string(), json!(["nas-key"]))
    );
    let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
    assert_eq!(
        methods[1..],
        ["pool.query", "alert.list", "smart.test.results"]
    );
    assert_eq!(nas.mock.lock().unwrap().handshakes, [None]);

    // 25.10 has no SMART method.
    nas.remove("smart.test.results");
    assert_eq!(
        source(&lios.poll("truenas").await, "truenas")["status"],
        "ok"
    );

    // A part that is refused leaves the rest, and keeps the earlier problems.
    nas.set("alert.list", Err(call_error("EACCES")));
    let body = lios.poll("truenas").await;
    let error = source(&body, "truenas")["error"].as_str().unwrap();
    assert!(
        error.contains("alerts: the API key is not allowed"),
        "{error}"
    );
    assert_finding(&body, "tank", "failed", "DEGRADED");
    assert_finding(&body, "Alert: ScrubPaused", "warning", "paused");
    assert!(!body.to_string().contains("leaky"));
}

#[tokio::test]
async fn a_rejected_truenas_key_asks_nothing_else() {
    let nas = nas().await;
    nas.set("auth.login_with_api_key", Ok(json!(false)));
    let lios = lios(
        "nas-rejected",
        defaults(&[
            ("truenas", "url", &nas.url),
            ("truenas", "api_key", "nas-secret-key"),
        ]),
    );
    let body = lios.poll("truenas").await;
    assert_eq!(source(&body, "truenas")["status"], "not_connected");
    assert_eq!(
        source(&body, "truenas")["error"],
        "login: the API key was rejected"
    );
    assert_eq!(nas.calls().len(), 1);
    assert!(!body.to_string().contains("nas-secret-key"));
}

#[tokio::test]
async fn a_truenas_error_without_an_id_is_not_waited_out() {
    let nas = nas().await;
    nas.set("auth.login_with_api_key", Err(json!({ "code": -32700 })));
    nas.mock.lock().unwrap().no_error_id = true;
    let lios = lios(
        "nas-null-id",
        defaults(&[
            ("truenas", "url", &nas.url),
            ("truenas", "api_key", "nas-key"),
        ]),
    );
    let body = tokio::time::timeout(Duration::from_secs(5), lios.poll("truenas"))
        .await
        .expect("answered at once");
    assert_eq!(
        source(&body, "truenas")["error"],
        "login: TrueNAS could not answer"
    );
}

/// An upgrade without the proof that the other side speaks WebSocket. `{accept}`
/// is replaced with the correct value for the client's key. Returns the address
/// and, once the client has hung up, what it sent after the handshake.
async fn false_upgrade(headers: String) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let after = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }
        let request = String::from_utf8_lossy(&request);
        let key = request
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_string())
            })
            .unwrap();
        let accept = derive_accept_key(key.as_bytes());
        let headers = headers.replace("{accept}", &accept);
        let answer = format!("HTTP/1.1 101 Switching Protocols\r\n{headers}\r\n");
        stream.write_all(answer.as_bytes()).await.unwrap();
        let mut after = Vec::new();
        let _ = stream.read_to_end(&mut after).await;
        after
    });
    (url, after)
}

#[tokio::test]
async fn the_truenas_key_waits_for_a_real_websocket() {
    let accept = "Sec-WebSocket-Accept: {accept}\r\n";
    for headers in [
        "Connection: Upgrade\r\nUpgrade: websocket\r\n".to_string(),
        "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: wrong\r\n"
            .to_string(),
        format!("Connection: keep-alive\r\nUpgrade: websocket\r\n{accept}"),
        format!("Connection: Upgrade\r\nUpgrade: websocket\r\nUpgrade: h2c\r\n{accept}"),
        format!(
            "Connection: Upgrade\r\nUpgrade: websocket\r\n{accept}Sec-WebSocket-Extensions: permessage-deflate\r\n"
        ),
        format!(
            "Connection: Upgrade\r\nUpgrade: websocket\r\n{accept}Sec-WebSocket-Protocol: chat\r\n"
        ),
        format!("Connection: Upgrade\r\nUpgrade: websocket\r\n{accept}{accept}"),
    ] {
        let (url, after) = false_upgrade(headers).await;
        let lios = lios(
            "nas-false-upgrade",
            defaults(&[("truenas", "url", &url), ("truenas", "api_key", "nas-key")]),
        );
        let body = lios.poll("truenas").await;
        assert_eq!(
            source(&body, "truenas")["error"],
            "pools: the answer is not a WebSocket"
        );
        assert!(after.await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_truenas_without_the_websocket_api_says_so() {
    let old = server().await;
    let lios = lios(
        "nas-old",
        defaults(&[
            ("truenas", "url", &old.url),
            ("truenas", "api_key", "nas-key"),
        ]),
    );
    let body = lios.poll("truenas").await;
    assert_eq!(source(&body, "truenas")["status"], "failed");
    assert!(source(&body, "truenas")["error"]
        .as_str()
        .unwrap()
        .contains("25.04 or newer"));
    only_gets(&old, "");
}

#[tokio::test]
async fn the_key_never_goes_over_plain_http_to_truenas() {
    let lios = lios(
        "nas-http",
        defaults(&[
            ("truenas", "url", "http://nas.invalid"),
            ("truenas", "api_key", "nas-key"),
        ]),
    );
    let body = lios.poll("truenas").await;
    assert_eq!(source(&body, "truenas")["status"], "not_connected");
    assert!(source(&body, "truenas")["error"]
        .as_str()
        .unwrap()
        .contains("https"));
}

#[tokio::test]
async fn app_settings_win_and_secrets_are_write_only() {
    let pve = proxmox().await;
    let lios = lios(
        "settings",
        defaults(&[("proxmox", "url", &pve.url), ("proxmox", "token", SECRET)]),
    );
    let field = |connector: &Value, key: &str| {
        connector["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["key"] == key)
            .unwrap()
            .clone()
    };

    // A server token does not follow an address entered in the app.
    let other = proxmox().await;
    let change = json!({ "values": { "url": other.url } });
    assert_eq!(lios.put("proxmox", change).await.0, StatusCode::BAD_REQUEST);
    assert!(other.seen().is_empty());

    let change = json!({ "values": { "url": other.url, "token": "app@pve!x=app-secret" } });
    let (status, connector) = lios.put("proxmox", change).await;
    assert_eq!(status, StatusCode::OK, "{connector}");
    assert_eq!(connector["status"], "ok");
    assert_eq!(field(&connector, "url")["source"], "app");
    assert_eq!(field(&connector, "token")["source"], "app");
    assert_eq!(field(&connector, "token")["value"], Value::Null);
    only_gets(&other, "PVEAPIToken=app@pve!x=app-secret");
    let (_, list) = lios.send("GET", "/v1/connectors", None).await;
    for secret in [SECRET, "app-secret"] {
        assert!(!list.to_string().contains(secret));
        assert!(!connector.to_string().contains(secret));
    }
    let saved = std::fs::read_to_string(lios.dir.join("settings.json")).unwrap();
    assert!(saved.contains("app-secret") && !saved.contains(SECRET));

    let change = json!({ "values": { "url": null, "token": null } });
    let (_, connector) = lios.put("proxmox", change).await;
    assert_eq!(field(&connector, "url")["source"], "server");
    for bad in [
        json!({ "threshold_percent": "101" }),
        json!({ "threshold_percent": "x" }),
    ] {
        let change = json!({ "values": bad });
        assert_eq!(lios.put("proxmox", change).await.0, StatusCode::BAD_REQUEST);
    }
    let (_, connector) = lios.put("proxmox", json!({ "enabled": false })).await;
    assert_eq!(connector["status"], "disabled");
    assert_eq!(
        source(&lios.overview().await, "proxmox")["status"],
        "disabled"
    );
}

#[test]
fn the_server_environment_names_checks_and_defaults() {
    let var = |name: &str| match name {
        "LIOS_CHECKS" => Some("Wiki page, shop".to_string()),
        "LIOS_CHECK_WIKI_PAGE_URL" => Some("http://wiki.invalid".to_string()),
        "LIOS_CHECK_WIKI_PAGE_STATUS" => Some("204".to_string()),
        "LIOS_PBS_MAX_AGE_DAYS" => Some("3".to_string()),
        _ => None,
    };
    let infra = InfraDefaults::from_env(var).unwrap();
    assert_eq!(infra.checks.len(), 2);
    assert_eq!(infra.checks[0].values["url"], "http://wiki.invalid");
    assert_eq!(infra.checks[0].values["status"], "204");
    assert!(infra.checks[1].values.is_empty());
    assert_eq!(infra.values[&("pbs", "max_age_days")], "3");
    assert!(infra.in_cluster.is_none());
}
