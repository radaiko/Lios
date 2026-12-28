//! Mail end to end: a mock MCP server and a mock model, through the sync and the API.
//! The mock answers in the shapes of mcp-email-server 1.17.0 behind supergateway.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::mail::MailService;
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_TOKEN: &str = "test-token-0123456789abcdef";
const MCP_TOKEN: &str = "mcp-test-token";

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../connectors/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[derive(Default)]
struct Mock {
    /// `(account, mail, INTERNALDATE)`
    inbox: Vec<(String, Value, DateTime<Utc>)>,
    tool_calls: Vec<(String, Value)>,
    sessions_opened: usize,
    sessions_closed: usize,
    http_status: Option<u16>,
    mark_answer: Option<String>,
    archive_answer: Option<String>,
    model_down: bool,
    model_requests: Vec<Value>,
    model_keys: Vec<String>,
}

type Shared = Arc<Mutex<Mock>>;

impl Mock {
    fn with_fixture_inbox() -> Self {
        let now = Utc::now();
        let inbox = fixture("mail_inbox.json")
            .as_array()
            .unwrap()
            .iter()
            .map(|mail| {
                let at = now - chrono::Duration::hours(mail["age_hours"].as_i64().unwrap());
                ("alpha".to_string(), mail.clone(), at)
            })
            .collect();
        Self {
            inbox,
            ..Default::default()
        }
    }

    fn calls(&self, tool: &str) -> Vec<Value> {
        self.tool_calls
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, args)| args.clone())
            .collect()
    }

    fn tool(&mut self, name: &str, args: &Value) -> Value {
        self.tool_calls.push((name.to_string(), args.clone()));
        let account = args["account_name"].as_str().unwrap_or("").to_string();
        match name {
            "list_available_accounts" => fixture("mail_accounts.json"),
            "list_emails_metadata" => {
                let time = |key: &str| {
                    DateTime::parse_from_rfc3339(args[key].as_str().unwrap())
                        .unwrap()
                        .with_timezone(&Utc)
                };
                let (since, before) = (time("since"), time("before"));
                let mut found: Vec<&(String, Value, DateTime<Utc>)> = self
                    .inbox
                    .iter()
                    .filter(|(a, _, at)| *a == account && *at >= since && *at < before)
                    .collect();
                found.sort_by_key(|(_, _, at)| std::cmp::Reverse(*at));
                let page = args["page"].as_u64().unwrap();
                let size = args["page_size"].as_u64().unwrap();
                let emails: Vec<Value> = found
                    .iter()
                    .skip(((page - 1) * size) as usize)
                    .take(size as usize)
                    .map(|(_, mail, at)| {
                        let mut mail = mail.clone();
                        let object = mail.as_object_mut().unwrap();
                        object.remove("body");
                        object.remove("age_hours");
                        object.insert("date".into(), json!(at.to_rfc3339()));
                        mail
                    })
                    .collect();
                json!({ "page": page, "page_size": size, "emails": emails, "total": found.len() })
            }
            "get_emails_content" => {
                let emails: Vec<Value> = args["email_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|id| {
                        self.inbox
                            .iter()
                            .find(|(a, m, _)| *a == account && m["email_id"] == *id)
                            .map(|(_, m, _)| json!({ "email_id": id, "body": m["body"] }))
                    })
                    .collect();
                json!({ "emails": emails, "failed_ids": [] })
            }
            "mark_emails_as_read" => {
                let count = args["email_ids"].as_array().unwrap().len();
                let answer = self
                    .mark_answer
                    .clone()
                    .unwrap_or_else(|| format!("Successfully marked {count} email(s) as read"));
                json!({ "result": answer })
            }
            "archive_emails" => {
                let count = args["email_ids"].as_array().unwrap().len();
                let answer = self.archive_answer.clone().unwrap_or_else(|| {
                    format!("Successfully archived {count} email(s) to Archive")
                });
                json!({ "result": answer })
            }
            "list_mailboxes" => json!({ "result": [
                { "name": "INBOX", "delimiter": "/", "flags": [] },
                { "name": "Papierkorb", "delimiter": "/", "flags": ["\\HasNoChildren", "\\Trash"] },
            ]}),
            "move_emails" => {
                let count = args["email_ids"].as_array().unwrap().len();
                let to = args["destination_mailbox"].as_str().unwrap();
                json!({ "result": format!("Successfully moved {count} email(s) to {to}") })
            }
            other => panic!("tool that must never be called: {other}"),
        }
    }
}

async fn mcp(State(mock): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let mut mock = mock.lock().unwrap();
    if let Some(status) = mock.http_status {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    if headers["authorization"] != format!("Bearer {MCP_TOKEN}").as_str() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let method = body["method"].as_str().unwrap();
    let result = if method == "initialize" {
        mock.sessions_opened += 1;
        json!({ "protocolVersion": "2025-03-26", "capabilities": {} })
    } else {
        assert_eq!(headers["mcp-session-id"], "session-1");
        if method == "notifications/initialized" {
            return StatusCode::ACCEPTED.into_response();
        }
        let value = mock.tool(
            body["params"]["name"].as_str().unwrap(),
            &body["params"]["arguments"],
        );
        json!({ "structuredContent": value, "isError": false })
    };
    let message = json!({ "jsonrpc": "2.0", "id": body["id"], "result": result });
    (
        [
            ("content-type", "text/event-stream"),
            ("mcp-session-id", "session-1"),
        ],
        format!("event: message\ndata: {message}\n\n"),
    )
        .into_response()
}

async fn end_session(State(mock): State<Shared>) -> StatusCode {
    mock.lock().unwrap().sessions_closed += 1;
    StatusCode::OK
}

async fn model(
    State(mock): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut mock = mock.lock().unwrap();
    let key = headers["authorization"].to_str().unwrap().to_string();
    mock.model_keys.push(key);
    mock.model_requests.push(body.clone());
    if mock.model_down {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let mail = body["messages"][1]["content"].as_str().unwrap();
    let answer = if mail.contains("Invoice") {
        "action_needed"
    } else if mail.contains("Unsubscribe") {
        "newsletter"
    } else {
        "fyi"
    };
    Json(json!({ "choices": [{ "message": { "content": answer } }] })).into_response()
}

async fn serve(mock: Shared) -> String {
    let app = Router::new()
        .route("/mcp", post(mcp).delete(end_session))
        .route("/v1/chat/completions", post(model))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

struct Setup {
    store: Arc<Store>,
    mail: Arc<MailService>,
    app: Router,
    mock: Shared,
}

/// What the server environment would hold.
fn environment(url: &str, accounts: &[&str]) -> ConnectorDefaults {
    let value = |v: &str| (!url.is_empty()).then(|| v.to_string());
    ConnectorDefaults {
        openrouter_api_key: None,
        openrouter_management_key: None,
        openrouter_base_url: None,
        litellm_base_url: None,
        litellm_api_key: None,
        claude: ClaudeConnector::new(ClaudeCli::new("/nonexistent", "/nonexistent")),
        codex_store: CodexAuthStore::new("/nonexistent/codex.json"),
        codex_endpoints: CodexEndpoints::default(),
        mail_url: value(url),
        mail_token: value(MCP_TOKEN),
        mail_accounts: accounts.iter().map(|a| a.to_string()).collect(),
        ai_base_url: value(url),
        ai_key: value("ai-key"),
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
        infra: Default::default(),
    }
}

fn settings_file() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let name = format!("lios-mail-{}-{n}.json", std::process::id());
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);
    path
}

fn setup_with(environment: ConnectorDefaults, mock: Shared) -> Setup {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let registry = Arc::new(Registry::load(settings_file(), environment).unwrap());
    let mail = Arc::new(MailService::new(
        registry.clone(),
        store.clone(),
        reqwest::Client::new(),
    ));
    let state = AppState::new(
        store.clone(),
        APP_TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
    .with_registry(registry)
    .with_mail(mail.clone());
    Setup {
        store,
        mail,
        app: router(state),
        mock,
    }
}

fn setup_at(url: &str, mock: Shared, accounts: &[&str]) -> Setup {
    setup_with(environment(url, accounts), mock)
}

async fn setup(mock: Mock, accounts: &[&str]) -> Setup {
    let mock = Arc::new(Mutex::new(mock));
    let url = serve(mock.clone()).await;
    setup_at(&url, mock, accounts)
}

async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {APP_TOKEN}"))
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn mail_view(setup: &Setup) -> Value {
    let (status, body) = call(&setup.app, "GET", "/v1/mail", None).await;
    assert_eq!(status, StatusCode::OK);
    body
}

fn item<'a>(view: &'a Value, id: &str) -> &'a Value {
    view["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["email_id"] == id)
        .unwrap()
}

#[tokio::test]
async fn syncs_classifies_and_reports_each_account() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha", "beta", "missing"]).await;

    let before = mail_view(&setup).await;
    assert_eq!(before["counts"], Value::Null, "nothing fetched is not zero");
    assert_eq!(before["accounts"][0]["error_kind"], "not_fetched");

    setup.mail.poll().await;
    setup.mail.poll().await;
    let view = mail_view(&setup).await;

    let account = |i: usize| view["accounts"][i].clone();
    assert_eq!(account(0)["status"], "ok");
    assert_eq!(account(0)["provider"], "mail:alpha");
    assert_eq!(account(0)["counts"]["action_needed"], 1);
    assert_eq!(account(0)["counts"]["newsletter"], 1);
    // An empty mailbox is a real zero, a missing account is not.
    assert_eq!(account(1)["status"], "ok");
    assert_eq!(account(1)["counts"]["fyi"], 0);
    assert_eq!(account(2)["status"], "not_connected");
    assert_eq!(account(2)["counts"], Value::Null);
    assert!(account(2)["reason"]
        .as_str()
        .unwrap()
        .contains("does not offer"));
    assert_eq!(view["complete"], false);

    // Older than 7 days is not read on the first sync; re-reading stores nothing twice.
    let items = view["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["email_id"], "101", "newest first");
    assert_eq!(items[0]["sender"], "Ada Example");
    assert_eq!(items[0]["snippet"], "Please pay invoice 1001 by Friday.");
    assert!(items[0].get("body").is_none());

    let mock = setup.mock.lock().unwrap();
    assert_eq!(mock.model_requests.len(), 2, "one model call per new mail");
    assert_eq!(mock.model_requests[0]["model"], "jarvis");
    assert_eq!(mock.model_requests[0]["disable_fallbacks"], true);
    // Two syncs, and one session to classify what the first one found.
    assert_eq!(mock.sessions_opened, 3);
    assert_eq!(mock.sessions_closed, 3);
    for args in mock.calls("get_emails_content") {
        assert!(args.get("mark_as_read").is_none());
    }
    assert!(mock.calls("mark_emails_as_read").is_empty());
}

#[tokio::test]
async fn failed_classification_stays_visible_and_is_retried() {
    let mut mock = Mock::with_fixture_inbox();
    mock.model_down = true;
    let setup = setup(mock, &["alpha"]).await;
    setup.mail.poll().await;

    let view = mail_view(&setup).await;
    assert_eq!(view["counts"]["unclassified"], 2);
    assert_eq!(item(&view, "101")["bucket"], "unclassified");
    assert_eq!(
        item(&view, "101")["snippet"],
        "Please pay invoice 1001 by Friday."
    );
    assert_eq!(view["classifier"]["status"], "failing");

    setup.mock.lock().unwrap().model_down = false;
    setup.mail.poll().await;
    let view = mail_view(&setup).await;
    assert_eq!(view["counts"]["unclassified"], 0);
    assert_eq!(item(&view, "101")["bucket"], "action_needed");
    assert_eq!(view["classifier"]["status"], "ok");
}

#[tokio::test]
async fn archived_and_deleted_mails_leave_the_list_and_deleting_moves_to_trash() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;

    let act = |action: &str, id: &str| json!({ "action": action, "items": [{ "account": "alpha", "email_id": id }] });
    for (body, expected) in [
        (act("shred", "101"), StatusCode::BAD_REQUEST),
        (act("delete", "999"), StatusCode::NOT_FOUND),
        (act("archive", "101"), StatusCode::OK),
        (act("delete", "102"), StatusCode::OK),
    ] {
        let (status, _) = call(&setup.app, "POST", "/v1/mail/action", Some(body)).await;
        assert_eq!(status, expected);
    }
    // Gone at once, before the mail server has answered.
    let view = mail_view(&setup).await;
    assert_eq!(view["items"].as_array().unwrap().len(), 0);
    assert_eq!(view["counts"]["action_needed"], 0);

    setup.mail.poll().await;
    setup.mail.poll().await;

    let mock = setup.mock.lock().unwrap();
    let archived = mock.calls("archive_emails");
    assert_eq!(archived.len(), 1, "sent once");
    assert_eq!(archived[0]["email_ids"], json!(["101"]));
    let moved = mock.calls("move_emails");
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0]["email_ids"], json!(["102"]));
    assert_eq!(moved[0]["source_mailbox"], "INBOX");
    assert_eq!(moved[0]["destination_mailbox"], "Papierkorb");
    assert!(mock.calls("delete_emails").is_empty());
}

#[tokio::test]
async fn a_mail_that_could_not_be_archived_comes_back_and_says_so() {
    let mut mock = Mock::with_fixture_inbox();
    mock.archive_answer = Some("Archive result [failed: 101; mailbox: Archive]".to_string());
    let setup = setup(mock, &["alpha"]).await;
    setup.mail.poll().await;

    let body = json!({ "action": "archive", "items": [{ "account": "alpha", "email_id": "101" }] });
    call(&setup.app, "POST", "/v1/mail/action", Some(body)).await;
    setup.mail.poll().await;
    setup.mail.poll().await;

    let view = mail_view(&setup).await;
    assert_eq!(item(&view, "101")["failed_action"], "archive");
    let calls = setup.mock.lock().unwrap().calls("archive_emails");
    assert_eq!(calls.len(), 1, "a failed action is not retried by itself");
}

#[tokio::test]
async fn mark_read_is_queued_sent_once_and_reported_per_mail() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;

    let both = json!({ "items": [
        { "account": "alpha", "email_id": "101" },
        { "account": "alpha", "email_id": "102" },
        { "account": "alpha", "email_id": "999" },
    ]});
    let (status, body) = call(&setup.app, "POST", "/v1/mail/read", Some(both)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"][0]["read_state"], "pending");
    assert_eq!(body["items"][2]["read_state"], "not_found");

    setup.mock.lock().unwrap().mark_answer =
        Some("Mark-read result [failed: 102; succeeded: 101]".to_string());
    setup.mail.poll().await;
    setup.mail.poll().await;

    let view = mail_view(&setup).await;
    assert_eq!(item(&view, "101")["read_state"], "read");
    assert_eq!(item(&view, "102")["read_state"], "failed");
    let marks = setup.mock.lock().unwrap().calls("mark_emails_as_read");
    assert_eq!(marks.len(), 1, "a failed mark is not retried by itself");
    assert_eq!(marks[0]["mailbox"], "INBOX");

    // Asking again queues only what is not read yet.
    let again = json!({ "items": [{ "account": "alpha", "email_id": "102" }] });
    let (_, body) = call(&setup.app, "POST", "/v1/mail/read", Some(again)).await;
    assert_eq!(body["items"][0]["read_state"], "pending");
}

#[tokio::test]
async fn opening_the_screen_resets_what_counts_as_new() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;
    let first = mail_view(&setup).await;
    assert_eq!(first["last_opened_at"], Value::Null);
    assert_eq!(item(&first, "101")["new"], true);

    let seen = json!({ "seen_until": first["generated_at"] });
    let (status, _) = call(&setup.app, "POST", "/v1/mail/opened", Some(seen)).await;
    assert_eq!(status, StatusCode::OK);

    let second = mail_view(&setup).await;
    assert_eq!(second["counts"]["action_needed"], 0);
    assert_eq!(second["items"].as_array().unwrap().len(), 2);
    assert_eq!(item(&second, "101")["new"], false);

    // A refresh during the first visit can keep its baseline.
    let (_, same_visit) = call(
        &setup.app,
        "GET",
        "/v1/mail?since=2000-01-01T00:00:00Z",
        None,
    )
    .await;
    assert_eq!(same_visit["counts"]["action_needed"], 1);
}

#[tokio::test]
async fn corrections_are_kept_per_sender_and_fed_to_the_model() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;

    let fix = json!({ "account": "alpha", "email_id": "102", "bucket": "fyi" });
    let (status, _) = call(&setup.app, "POST", "/v1/mail/bucket", Some(fix)).await;
    assert_eq!(status, StatusCode::OK);
    let view = mail_view(&setup).await;
    assert_eq!(item(&view, "102")["bucket"], "fyi");
    assert_eq!(item(&view, "102")["corrected"], true);

    {
        let mut mock = setup.mock.lock().unwrap();
        let mut next = mock.inbox[1].clone();
        next.1["email_id"] = json!("103");
        next.2 = Utc::now() - chrono::Duration::seconds(5);
        mock.inbox.push(next);
    }
    setup.mail.poll().await;
    let mock = setup.mock.lock().unwrap();
    let prompt = mock.model_requests.last().unwrap()["messages"][0]["content"].clone();
    assert!(prompt
        .as_str()
        .unwrap()
        .contains("corrected an earlier mail from this sender to: fyi"));
}

#[tokio::test]
async fn pages_through_more_mail_than_one_window_holds() {
    let mut mock = Mock::default();
    let now = Utc::now();
    for i in 0..1234 {
        let mail = json!({
            "email_id": i.to_string(), "subject": "Invented", "sender": "a@example.test",
            "body": "Text",
        });
        mock.inbox.push((
            "alpha".into(),
            mail,
            now - chrono::Duration::seconds(60 + i * 300),
        ));
    }
    let setup = setup(mock, &["alpha"]).await;
    setup.mail.poll().await;

    let view = mail_view(&setup).await;
    assert_eq!(view["accounts"][0]["status"], "ok");
    let counts = view["accounts"][0]["counts"].as_object().unwrap();
    let total: u64 = counts.values().map(|v| v.as_u64().unwrap()).sum();
    assert_eq!(total, 1234);
    assert!(setup.store.mail_sync("alpha").unwrap().cursor.unwrap() >= now);
}

#[tokio::test]
async fn failures_are_told_apart_and_keep_what_was_fetched() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;
    let cursor = setup.store.mail_sync("alpha").unwrap().cursor;

    for (code, status, kind) in [
        (401, "not_connected", "not_connected"),
        (429, "stale", "rate_limited"),
        (500, "stale", "http"),
    ] {
        setup.mock.lock().unwrap().http_status = Some(code);
        setup.mail.poll().await;
        let view = mail_view(&setup).await;
        assert_eq!(view["accounts"][0]["status"], status);
        assert_eq!(view["accounts"][0]["error_kind"], kind);
        assert_eq!(view["counts"]["action_needed"], 1);
        assert_eq!(view["complete"], false);
        assert!(!view.to_string().contains(MCP_TOKEN));
    }
    assert_eq!(setup.store.mail_sync("alpha").unwrap().cursor, cursor);
}

#[tokio::test]
async fn unreachable_server_and_missing_settings_have_no_counts() {
    let gone = setup_at("http://127.0.0.1:1", Default::default(), &["alpha"]);
    gone.mail.poll().await;
    let view = mail_view(&gone).await;
    assert_eq!(view["accounts"][0]["status"], "stale");
    assert_eq!(view["accounts"][0]["error_kind"], "network");
    assert_eq!(view["counts"], Value::Null);
    assert!(!view.to_string().contains("127.0.0.1"));

    let unset = setup_at("", Default::default(), &["alpha"]);
    unset.mail.poll().await;
    let view = mail_view(&unset).await;
    assert_eq!(view["accounts"][0]["status"], "not_connected");
    assert_eq!(view["counts"], Value::Null);
}

#[tokio::test]
async fn mail_endpoints_need_the_app_token() {
    let setup = setup(Mock::default(), &["alpha"]).await;
    for (method, path) in [
        ("GET", "/v1/mail"),
        ("POST", "/v1/mail/opened"),
        ("POST", "/v1/mail/read"),
        ("POST", "/v1/mail/bucket"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"seen_until":"2026-01-01T00:00:00Z","items":[],"account":"a","email_id":"1","bucket":"fyi"}"#,
            ))
            .unwrap();
        let response = setup.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

async fn change(setup: &Setup, body: Value) -> (StatusCode, Value) {
    call(&setup.app, "PUT", "/v1/connectors/mail", Some(body)).await
}

fn entry<'a>(list: &'a Value, key: &str, name: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|e| e[key] == name)
        .unwrap()
}

#[tokio::test]
async fn environment_is_the_default_and_secrets_stay_on_the_server() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    let (status, list) = call(&setup.app, "GET", "/v1/connectors", None).await;
    assert_eq!(status, StatusCode::OK);
    let connector = entry(&list["connectors"], "id", "mail");
    assert_eq!(connector["group"], "Mail");
    assert_eq!(
        entry(&connector["fields"], "key", "url")["source"],
        "server"
    );
    assert_eq!(
        entry(&connector["fields"], "key", "token")["source"],
        "server"
    );
    assert_eq!(
        entry(&connector["fields"], "key", "model")["value"],
        "default"
    );
    assert_eq!(connector["accounts"][0]["name"], "alpha");
    assert_eq!(connector["accounts"][0]["source"], "server");
    for secret in [MCP_TOKEN, "ai-key"] {
        assert!(!list.to_string().contains(secret));
    }
    // The server's token must not follow a URL entered in the app.
    let (status, _) = change(&setup, json!({ "values": { "url": "http://elsewhere" } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn values_from_the_app_win_and_are_checked_at_once() {
    let mock = Arc::new(Mutex::new(Mock::with_fixture_inbox()));
    let url = serve(mock.clone()).await;
    let mut environment = environment(&url, &["alpha"]);
    environment.mail_token = Some("outdated-token".into());
    environment.mail_url = None;
    let setup = setup_with(environment, mock);
    setup.mail.poll().await;
    assert_eq!(
        mail_view(&setup).await["accounts"][0]["status"],
        "not_connected"
    );

    let values = json!({ "values": {
        "url": url, "token": MCP_TOKEN,
    }});
    let (status, _) = call(
        &setup.app,
        "PUT",
        "/v1/models/default",
        Some(json!({"values": {"model": "other-local", "key": "app-key"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, connector) = change(&setup, values).await;
    assert_eq!(status, StatusCode::OK);
    // No poll in between: the change itself checked the connection.
    assert_eq!(connector["status"], "ok", "{connector}");
    assert_eq!(connector["accounts"][0]["status"], "ok");
    assert_eq!(entry(&connector["fields"], "key", "token")["source"], "app");
    for secret in [MCP_TOKEN, "app-key"] {
        assert!(!connector.to_string().contains(secret));
    }

    setup.mail.poll().await;
    let mock = setup.mock.lock().unwrap();
    assert_eq!(mock.model_keys[0], "Bearer app-key");
    assert_eq!(mock.model_requests[0]["model"], "other-local");
    assert_eq!(mock.model_requests[0]["disable_fallbacks"], true);
}

#[tokio::test]
async fn accounts_are_added_switched_off_and_removed_at_runtime() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    setup.mail.poll().await;

    let (_, connector) = change(
        &setup,
        json!({ "accounts": { "beta": true, "nobody": true } }),
    )
    .await;
    let accounts = &connector["accounts"];
    assert_eq!(entry(accounts, "name", "beta")["status"], "ok");
    assert_eq!(entry(accounts, "name", "beta")["source"], "app");
    let nobody = entry(accounts, "name", "nobody");
    assert_eq!(nobody["status"], "not_connected");
    assert!(nobody["error"].as_str().unwrap().contains("does not offer"));
    assert_eq!(connector["status"], "not_connected");

    let listed = setup
        .mock
        .lock()
        .unwrap()
        .calls("list_emails_metadata")
        .len();
    let (_, connector) = change(
        &setup,
        json!({ "accounts": { "alpha": false, "nobody": null } }),
    )
    .await;
    assert_eq!(
        entry(&connector["accounts"], "name", "alpha")["status"],
        "disabled"
    );
    assert_eq!(connector["accounts"].as_array().unwrap().len(), 2);
    let view = mail_view(&setup).await;
    assert_eq!(view["accounts"].as_array().unwrap().len(), 1);
    assert!(view["items"].as_array().unwrap().is_empty());
    for args in &setup.mock.lock().unwrap().calls("list_emails_metadata")[listed..] {
        assert_eq!(args["account_name"], "beta");
    }
    let read = json!({ "items": [{ "account": "alpha", "email_id": "101" }] });
    let (_, result) = call(&setup.app, "POST", "/v1/mail/read", Some(read)).await;
    assert_eq!(result["items"][0]["read_state"], "not_found");

    // Switching it on again brings its mail back; a server account can also be removed.
    change(&setup, json!({ "accounts": { "alpha": true } })).await;
    assert_eq!(
        mail_view(&setup).await["items"].as_array().unwrap().len(),
        2
    );
    let (_, connector) = change(&setup, json!({ "accounts": { "alpha": null } })).await;
    assert_eq!(connector["accounts"].as_array().unwrap().len(), 1);

    let (status, _) = change(&setup, json!({ "accounts": { "a,b": true } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let other = Some(json!({ "accounts": { "beta": true } }));
    let (status, _) = call(&setup.app, "PUT", "/v1/connectors/openrouter", other).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn mail_switched_off_is_not_fetched() {
    let setup = setup(Mock::with_fixture_inbox(), &["alpha"]).await;
    let (_, connector) = change(&setup, json!({ "enabled": false })).await;
    assert_eq!(connector["status"], "disabled");
    setup.mail.poll().await;
    let view = mail_view(&setup).await;
    assert_eq!(view["enabled"], false);
    assert_eq!(view["counts"], Value::Null);
    assert_eq!(setup.mock.lock().unwrap().sessions_opened, 0);

    let (_, connector) = change(&setup, json!({ "enabled": true })).await;
    assert_eq!(connector["status"], "ok");
}
