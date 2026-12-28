//! Documents end to end: invented documents behind a mock Paperless MCP server, a mock
//! model, the real service, store and API.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::documents::DocumentService;
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";
const MCP_TOKEN: &str = "paperless-server-token";

#[derive(Clone, Copy, PartialEq, Default)]
enum Source {
    #[default]
    Up,
    Down,
    /// The bridge rejects the token.
    Unauthorized,
    /// Paperless behind the server rejects its token.
    ToolUnauthorized,
    Unordered,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Model {
    #[default]
    Good,
    Down,
    Prose,
}

#[derive(Clone, Copy)]
enum Meanwhile {
    Add,
    DeleteNewest,
}

#[derive(Default)]
struct Mock {
    /// `(id, title, added)`; served newest added first.
    documents: Mutex<Vec<(i64, String, DateTime<Utc>)>>,
    source: Mutex<Source>,
    model: Mutex<Model>,
    /// Tool name and arguments of every call.
    calls: Mutex<Vec<(String, Value)>>,
    /// Added or deleted when the second page is first asked for.
    meanwhile: Mutex<Option<Meanwhile>>,
    /// Text cannot be fetched.
    no_text: Mutex<bool>,
    /// Bearer tokens the MCP server saw.
    tokens: Mutex<Vec<String>>,
    /// Every request the model got.
    asked: Mutex<Vec<Value>>,
}

impl Mock {
    fn add(&self, id: i64, title: &str, minutes_ago: i64) {
        let added = Utc::now() - chrono::Duration::minutes(minutes_ago);
        self.documents
            .lock()
            .unwrap()
            .push((id, title.to_string(), added));
    }

    fn source(&self, source: Source) {
        *self.source.lock().unwrap() = source;
    }

    fn model(&self, model: Model) {
        *self.model.lock().unwrap() = model;
    }

    fn tools(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|c| c.0.clone())
            .collect()
    }

    fn pages(&self) -> Vec<u64> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .filter(|c| c.0 == "list_documents")
            .map(|c| c.1["page"].as_u64().unwrap())
            .collect()
    }
}

fn sse(id: &Value, result: Value) -> Response {
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result});
    (
        [("content-type", "text/event-stream")],
        format!("event: message\ndata: {message}\n\n"),
    )
        .into_response()
}

fn tool_text(id: &Value, value: Value) -> Response {
    sse(
        id,
        json!({"content": [{"type": "text", "text": value.to_string()}]}),
    )
}

async fn mcp(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let source = *mock.source.lock().unwrap();
    let auth = headers["authorization"].to_str().unwrap().to_string();
    mock.tokens.lock().unwrap().push(auth);
    match source {
        Source::Down => return StatusCode::BAD_GATEWAY.into_response(),
        Source::Unauthorized => return StatusCode::UNAUTHORIZED.into_response(),
        _ => {}
    }
    let id = &body["id"];
    match body["method"].as_str().unwrap() {
        "initialize" => (
            [("mcp-session-id", "session-1")],
            Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        )
            .into_response(),
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/call" => {
            assert_eq!(headers["mcp-session-id"], "session-1");
            let name = body["params"]["name"].as_str().unwrap().to_string();
            let args = body["params"]["arguments"].clone();
            mock.calls
                .lock()
                .unwrap()
                .push((name.clone(), args.clone()));
            if source == Source::ToolUnauthorized {
                let text = json!({"error": "Invalid token", "status": 401}).to_string();
                return sse(
                    id,
                    json!({"isError": true, "content": [{"type": "text",
                           "text": format!("MCP error -32603: {text}")}]}),
                );
            }
            if args["page"] == 2 {
                match mock.meanwhile.lock().unwrap().take() {
                    Some(Meanwhile::Add) => {
                        mock.add(1001, "during", 0);
                        mock.add(1002, "during", 0);
                    }
                    Some(Meanwhile::DeleteNewest) => {
                        let mut all = mock.documents.lock().unwrap();
                        all.sort_by_key(|d| std::cmp::Reverse(d.2));
                        all.remove(0);
                    }
                    None => {}
                }
            }
            if name == "get_document_content" && *mock.no_text.lock().unwrap() {
                return sse(id, json!({"isError": true, "content": []}));
            }
            let mut documents = mock.documents.lock().unwrap().clone();
            documents.sort_by_key(|d| std::cmp::Reverse(d.2));
            if source == Source::Unordered {
                documents.reverse();
            }
            match name.as_str() {
                "list_documents" => {
                    assert_eq!(args["ordering"], "-added");
                    let size = args["page_size"].as_u64().unwrap() as usize;
                    let page = args["page"].as_u64().unwrap() as usize;
                    let results: Vec<Value> = documents
                        .iter()
                        .skip((page - 1) * size)
                        .take(size)
                        .map(|(id, title, added)| {
                            json!({
                                "id": id,
                                "title": title,
                                "correspondent": {"id": 1, "name": "Example Utility"},
                                "document_type": {"id": 2, "name": "Letter"},
                                "tags": [{"id": 3, "name": "inbox"}],
                                "created": "2026-03-01",
                                "added": added.to_rfc3339(),
                            })
                        })
                        .collect();
                    let next = (page * size < documents.len()).then_some("http://paperless/next");
                    tool_text(
                        id,
                        json!({"count": documents.len(), "next": next, "results": results}),
                    )
                }
                "get_document_content" => {
                    let wanted = args["id"].as_i64().unwrap();
                    let title = &documents.iter().find(|d| d.0 == wanted).unwrap().1;
                    let text = format!("Text of {title}. {}", "lorem ".repeat(2000));
                    tool_text(id, json!({"id": wanted, "title": title, "content": text}))
                }
                other => panic!("tool {other} must never be called"),
            }
        }
        other => panic!("method {other}"),
    }
}

/// Needs action when the title contains "invoice".
async fn complete(State(mock): State<Arc<Mock>>, Json(body): Json<Value>) -> Response {
    mock.asked.lock().unwrap().push(body.clone());
    let answer = |content: String| {
        Json(json!({"choices": [{"message": {"content": content}}]})).into_response()
    };
    match *mock.model.lock().unwrap() {
        Model::Down => StatusCode::BAD_GATEWAY.into_response(),
        Model::Prose => answer("Probably yes.".to_string()),
        Model::Good => {
            let user: Value =
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            let needs = user["title"].as_str().unwrap().contains("invoice");
            answer(
                json!({"needs_action": needs,
                       "reason": if needs { "an amount is due" } else { "information only" },
                       "actions": if needs { vec!["pay"] } else { vec![] }})
                .to_string(),
            )
        }
    }
}

async fn mock() -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let app = Router::new()
        .route("/mcp", post(mcp).delete(|| async { StatusCode::OK }))
        .route("/v1/chat/completions", post(complete))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), mock)
}

fn defaults(dir: &Path, url: &str, key: Option<&str>) -> ConnectorDefaults {
    ConnectorDefaults {
        openrouter_api_key: None,
        openrouter_management_key: None,
        openrouter_base_url: None,
        litellm_base_url: None,
        litellm_api_key: None,
        claude: ClaudeConnector::new(ClaudeCli::new(dir.join("claude"), dir.join("c"))),
        codex_store: CodexAuthStore::new(dir.join("codex.json")),
        codex_endpoints: CodexEndpoints::default(),
        mail_url: None,
        mail_token: None,
        mail_accounts: Vec::new(),
        ai_base_url: Some(url.to_string()),
        ai_key: key.map(str::to_string),
        ai_model: None,
        ha_instances: Vec::new(),
        caldav_url: None,
        caldav_username: None,
        caldav_password: None,
        news_prompt: None,
        news_feeds: Vec::new(),
        paperless_url: Some(url.to_string()),
        paperless_token: Some(MCP_TOKEN.to_string()),
        paperless_web_url: None,
        documents_prompt: Some("server prompt".to_string()),
        infra: Default::default(),
    }
}

struct Lios {
    app: Router,
    documents: Arc<DocumentService>,
    store: Arc<Store>,
    dir: PathBuf,
}

fn lios(tag: &str, url: &str, key: Option<&str>) -> Lios {
    let dir = std::env::temp_dir().join(format!(
        "lios-documents-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let registry =
        Arc::new(Registry::load(dir.join("settings.json"), defaults(&dir, url, key)).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let documents = Arc::new(DocumentService::new(
        registry.clone(),
        store.clone(),
        reqwest::Client::new(),
        Tz::UTC,
    ));
    let state = AppState::new(
        store.clone(),
        TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
    .with_registry(registry)
    .with_documents(documents.clone());
    Lios {
        app: router(state),
        documents,
        store,
        dir,
    }
}

impl Lios {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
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

    async fn list(&self) -> Value {
        let (status, body) = self.call(Method::GET, "/v1/documents", None).await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn update(&self, change: Value) -> (StatusCode, Value) {
        self.call(Method::PUT, "/v1/connectors/documents", Some(change))
            .await
    }
}

impl Drop for Lios {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn titles(body: &Value) -> Vec<&str> {
    body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn the_first_read_is_a_baseline_and_later_documents_are_new() {
    let (url, mock) = mock().await;
    // An archive of 250, one a day, and only the newest page of it is read.
    for id in 1..=250 {
        mock.add(id, "old invoice", (251 - id) * 1440);
    }
    let lios = lios("baseline", &url, Some("model-key"));

    let body = lios.list().await;
    assert_eq!(body["source"]["status"], "pending");
    assert!(body["new_count"].is_null() && body["needs_action_count"].is_null());

    lios.documents.poll().await;
    let body = lios.list().await;
    assert_eq!(body["source"]["status"], "ok");
    assert_eq!(body["new_count"], 0);
    assert!(titles(&body).is_empty());
    assert_eq!(mock.pages(), [1]);
    assert!(mock.asked.lock().unwrap().is_empty());

    mock.add(251, "electricity invoice", 2);
    mock.add(252, "newsletter", 1);
    lios.documents.poll().await;
    // Read again within the overlap: still once each.
    lios.documents.poll().await;

    let body = lios.list().await;
    assert_eq!(titles(&body), ["newsletter", "electricity invoice"]);
    assert_eq!(body["new_count"], 2);
    assert_eq!(body["needs_action_count"], 1);
    assert_eq!(body["unclassified_count"], 0);
    let invoice = &body["items"][1];
    assert_eq!(invoice["needs_action"], true);
    assert_eq!(invoice["reason"], "an amount is due");
    assert_eq!(invoice["actions"], json!(["pay"]));
    assert_eq!(invoice["correspondent"], "Example Utility");
    assert_eq!(invoice["document_type"], "Letter");
    assert_eq!(invoice["tags"], json!(["inbox"]));
    assert_eq!(invoice["created"], "2026-03-01");
    assert_eq!(invoice["new"], true);
    let snippet = invoice["snippet"].as_str().unwrap();
    assert!(snippet.starts_with("Text of electricity") && snippet.chars().count() == 200);

    let asked = mock.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 2);
    assert_eq!(asked[0]["disable_fallbacks"], true);
    assert_eq!(asked[0]["model"], "jarvis");
    let system = asked[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("server prompt"));
    let user = asked[0]["messages"][1]["content"].as_str().unwrap();
    assert!(user.len() < 4600, "the excerpt is bounded");

    // Only the two read tools, ever.
    assert!(mock
        .tools()
        .iter()
        .all(|t| t == "list_documents" || t == "get_document_content"));

    let (status, seen) = lios
        .call(
            Method::POST,
            "/v1/documents/seen",
            Some(json!({"ids": [251]})),
        )
        .await;
    assert_eq!((status, &seen["seen"]), (StatusCode::OK, &json!(1)));
    let body = lios.list().await;
    assert_eq!(body["new_count"], 1);
    assert_eq!(body["needs_action_count"], 0);
    assert_eq!(body["items"][1]["new"], false);

    // Counts per day for the recap, not changed by opening.
    let daily = lios.store.document_daily().unwrap();
    assert_eq!(daily.len(), 1);
    assert_eq!((daily[0].1, daily[0].2), (2, 1));
}

#[tokio::test]
async fn a_backlog_after_a_downtime_is_read_over_all_pages() {
    let (url, mock) = mock().await;
    mock.add(1, "old", 10 * 1440);
    let lios = lios("paging", &url, None);
    lios.documents.poll().await;
    // 230 new ones, spread over more than the overlap.
    for id in 2..=231 {
        mock.add(id, "scan", (232 - id) * 30);
    }
    mock.calls.lock().unwrap().clear();
    lios.documents.sync().await;
    assert_eq!(mock.pages(), [1, 2, 3, 1, 2, 3]);
    let body = lios.list().await;
    assert_eq!(body["new_count"], 230);
    // Everything counted can be opened, also beyond the newest 200.
    assert_eq!(body["items"].as_array().unwrap().len(), 230);
}

#[tokio::test]
async fn documents_changing_while_paging_are_neither_an_error_nor_lost() {
    for (tag, meanwhile, expected) in [
        ("added", Meanwhile::Add, 152),
        ("deleted", Meanwhile::DeleteNewest, 150),
    ] {
        let (url, mock) = mock().await;
        mock.add(1, "old", 10 * 1440);
        let lios = lios(tag, &url, None);
        lios.documents.poll().await;
        for id in 2..=151 {
            mock.add(id, "scan", (152 - id) * 30);
        }
        *mock.meanwhile.lock().unwrap() = Some(meanwhile);
        lios.documents.sync().await;
        let body = lios.list().await;
        assert_eq!(body["source"]["status"], "ok", "{tag}");
        assert_eq!(body["new_count"], expected, "{tag}");
    }
}

#[tokio::test]
async fn text_that_cannot_be_fetched_is_said() {
    let (url, mock) = mock().await;
    let lios = lios("notext", &url, Some("model-key"));
    lios.documents.poll().await;
    mock.add(1, "invoice", 1);
    *mock.no_text.lock().unwrap() = true;
    lios.documents.poll().await;
    let body = lios.list().await;
    assert_eq!(body["source"]["status"], "ok");
    assert_eq!(body["ai"]["status"], "failing");
    *mock.no_text.lock().unwrap() = false;
    lios.documents.poll().await;
    assert_eq!(lios.list().await["ai"]["status"], "ok");
}

#[tokio::test]
async fn an_empty_archive_counts_its_first_document() {
    let (url, mock) = mock().await;
    let lios = lios("empty", &url, None);
    lios.documents.poll().await;
    assert_eq!(lios.list().await["new_count"], 0);
    mock.add(1, "first", 1);
    lios.documents.poll().await;
    assert_eq!(lios.list().await["new_count"], 1);
}

#[tokio::test]
async fn a_failing_model_leaves_documents_listed_and_retried() {
    let (url, mock) = mock().await;
    let lios = lios("ai", &url, Some("model-key"));
    lios.documents.poll().await;
    mock.add(1, "water invoice", 1);
    for failure in [Model::Down, Model::Prose] {
        mock.model(failure);
        lios.documents.poll().await;
        let body = lios.list().await;
        assert_eq!(body["ai"]["status"], "failing");
        assert_eq!(body["ai"]["pending"], 1);
        assert_eq!(body["new_count"], 1);
        assert_eq!(body["unclassified_count"], 1);
        assert!(body["items"][0]["needs_action"].is_null());
    }
    mock.model(Model::Good);
    lios.documents.poll().await;
    let body = lios.list().await;
    assert_eq!(body["ai"]["status"], "ok");
    assert_eq!(body["needs_action_count"], 1);
    assert_eq!(lios.store.document_daily().unwrap()[0].2, 1);
}

#[tokio::test]
async fn without_a_model_key_it_says_so_and_reads_no_text() {
    let (url, mock) = mock().await;
    let lios = lios("nokey", &url, None);
    lios.documents.poll().await;
    mock.add(1, "invoice", 1);
    lios.documents.poll().await;
    let body = lios.list().await;
    assert_eq!(body["ai"]["status"], "needs_key");
    assert!(body["ai"]["reason"]
        .as_str()
        .unwrap()
        .contains("needs model key"));
    assert_eq!(body["new_count"], 1);
    assert!(body["items"][0]["needs_action"].is_null());
    assert!(!mock.tools().contains(&"get_document_content".to_string()));

    let (_, connectors) = lios.call(Method::GET, "/v1/connectors", None).await;
    let documents = connectors["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "documents")
        .unwrap();
    assert_eq!(documents["group"], "Documents");
    assert!(documents["notice"]
        .as_str()
        .unwrap()
        .contains("needs model key"));
}

#[tokio::test]
async fn an_unavailable_source_is_said_and_never_shown_as_zero() {
    let (url, mock) = mock().await;
    let lios = lios("down", &url, Some("model-key"));
    for (source, status) in [
        (Source::Down, "failed"),
        (Source::Unauthorized, "not_connected"),
        (Source::ToolUnauthorized, "not_connected"),
        (Source::Unordered, "failed"),
    ] {
        mock.source(source);
        mock.add(1, "one", 2000);
        mock.add(2, "two", 1);
        lios.documents.poll().await;
        let body = lios.list().await;
        assert_eq!(body["source"]["status"], status);
        assert!(body["source"]["error"].is_string());
        assert!(body["new_count"].is_null());
        mock.documents.lock().unwrap().clear();
    }
    mock.source(Source::Up);
    lios.documents.poll().await;
    mock.add(3, "three", 1);
    lios.documents.poll().await;
    // Down again: what was read stays, with the failure beside it.
    mock.source(Source::Down);
    lios.documents.poll().await;
    let body = lios.list().await;
    assert_eq!(body["source"]["status"], "failed");
    assert_eq!(body["new_count"], 1);
}

#[tokio::test]
async fn settings_from_the_app_win_and_secrets_stay_secret() {
    let (url, mock) = mock().await;
    let lios = lios("settings", &url, Some("model-key"));
    lios.documents.poll().await;
    mock.add(1, "kept until the server changes", 1);
    lios.documents.poll().await;

    // A new address does not get the server's token.
    let other = format!("{url}/mcp");
    let (status, body) = lios.update(json!({"values": {"url": other}})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("token"));

    let (status, body) = lios
        .update(json!({"values": {
            "token": "app-secret-token",
            "prompt": "app prompt\nsecond line",
            "web_url": "https://paperless.example/",
        }}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let shown = body.to_string();
    assert!(!shown.contains("app-secret-token") && !shown.contains(MCP_TOKEN));
    let field = |key: &str| {
        body["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["key"] == key)
            .unwrap()
            .clone()
    };
    assert_eq!(field("token")["source"], "app");
    assert!(field("token")["value"].is_null());
    assert_eq!(field("url")["source"], "server");
    assert_eq!(field("prompt")["value"], "app prompt\nsecond line");
    assert_eq!(
        mock.tokens.lock().unwrap().last().unwrap(),
        "Bearer app-secret-token"
    );
    let listed = lios.list().await;
    assert_eq!(
        listed["items"][0]["url"],
        "https://paperless.example/documents/1/details"
    );

    mock.add(2, "judged with the app prompt", 0);
    lios.documents.poll().await;
    let asked = mock.asked.lock().unwrap().last().unwrap().clone();
    assert!(asked.to_string().contains("app prompt"));

    // Another address may be another archive: what was read is dropped and re-baselined.
    let (status, _) = lios
        .update(json!({"values": {"url": format!("{url}/mcp?v=2"), "token": "t"}}))
        .await;
    assert_eq!(status, StatusCode::OK);
    lios.documents.poll().await;
    let body = lios.list().await;
    assert!(titles(&body).is_empty());
    assert_eq!(body["new_count"], 0);
    assert_eq!(lios.store.document_daily().unwrap()[0].1, 2);

    // Off: nothing is asked of the server.
    lios.update(json!({"enabled": false})).await;
    let before = mock.tokens.lock().unwrap().len();
    lios.documents.poll().await;
    assert_eq!(mock.tokens.lock().unwrap().len(), before);
    assert_eq!(lios.list().await["enabled"], false);
}
