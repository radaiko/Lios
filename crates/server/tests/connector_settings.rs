use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Json;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::codex::CodexTokens;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lios-settings-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn defaults(dir: &Path, openrouter_url: &str) -> ConnectorDefaults {
    ConnectorDefaults {
        openrouter_api_key: Some("server-key".to_string()),
        openrouter_management_key: None,
        openrouter_base_url: Some(openrouter_url.to_string()),
        litellm_base_url: Some("http://litellm.invalid".to_string()),
        litellm_api_key: Some("server-litellm-key".to_string()),
        claude: ClaudeConnector::new(ClaudeCli::new(
            dir.join("claude"),
            dir.join("claude-config"),
        )),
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
        infra: Default::default(),
    }
}

/// An OpenRouter that records which key each request used.
async fn openrouter_mock() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = |seen: Arc<Mutex<Vec<String>>>, body: Value| {
        get(move |headers: HeaderMap| async move {
            let auth = headers["authorization"].to_str().unwrap().to_string();
            seen.lock().unwrap().push(auth);
            Json(body)
        })
    };
    let app = Router::new()
        .route(
            "/credits",
            record(
                seen.clone(),
                json!({"data": {"total_credits": 10.0, "total_usage": 4.0}}),
            ),
        )
        .route("/key", record(seen.clone(), json!({"data": {}})));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

fn app(dir: &Path, openrouter_url: &str) -> (Router, Arc<Registry>) {
    let registry =
        Arc::new(Registry::load(dir.join("settings.json"), defaults(dir, openrouter_url)).unwrap());
    let state = AppState::new(
        Arc::new(Store::open_in_memory().unwrap()),
        TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
    .with_registry(registry.clone());
    (router(state), registry)
}

async fn send(app: &Router, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn parse(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

fn field<'a>(connector: &'a Value, key: &str) -> &'a Value {
    connector["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == key)
        .unwrap()
}

fn providers(body: &str) -> Vec<String> {
    parse(body)["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["provider"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn settings_need_the_app_token() {
    let dir = temp_dir("auth");
    let (app, _) = app(&dir, "http://openrouter.invalid");
    for (method, uri) in [
        ("GET", "/v1/connectors"),
        ("PUT", "/v1/connectors/openrouter"),
        ("POST", "/v1/connectors/codex/disconnect"),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::from(r#"{"enabled":false}"#))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert!(!dir.join("settings.json").exists());
}

#[tokio::test]
async fn app_key_is_used_persisted_and_never_returned() {
    let dir = temp_dir("key");
    let (url, seen) = openrouter_mock().await;
    let (app, _) = app(&dir, &url);

    let (status, body) = send(&app, "GET", "/v1/connectors", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("server-key") && !body.contains("server-litellm-key"));
    let list = parse(&body);
    assert_eq!(field(&list["connectors"][0], "api_key")["source"], "server");

    let (status, body) = send(
        &app,
        "PUT",
        "/v1/connectors/openrouter",
        r#"{"values":{"api_key":" app-key "}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("app-key"), "{body}");
    let connector = parse(&body);
    assert_eq!(connector["status"], "ok");
    assert_eq!(field(&connector, "api_key")["source"], "app");
    assert!(field(&connector, "api_key")["value"].is_null());
    assert_eq!(seen.lock().unwrap().last().unwrap(), "Bearer app-key");

    // A restart keeps it; only the owner can read the file.
    let reloaded = Registry::load(dir.join("settings.json"), defaults(&dir, &url)).unwrap();
    assert_eq!(
        reloaded.value("openrouter", "api_key").0.as_deref(),
        Some("app-key")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(dir.join("settings.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    // Removing the override goes back to the server's key.
    let (_, body) = send(
        &app,
        "PUT",
        "/v1/connectors/openrouter",
        r#"{"values":{"api_key":null}}"#,
    )
    .await;
    assert_eq!(field(&parse(&body), "api_key")["source"], "server");
    assert_eq!(seen.lock().unwrap().last().unwrap(), "Bearer server-key");
}

#[tokio::test]
async fn a_disabled_connector_is_not_fetched_or_listed() {
    let dir = temp_dir("disable");
    let (url, seen) = openrouter_mock().await;
    let (app, registry) = app(&dir, &url);

    let (status, body) = send(
        &app,
        "PUT",
        "/v1/connectors/openrouter",
        r#"{"enabled":false}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(parse(&body)["status"], "disabled");
    assert!(seen.lock().unwrap().is_empty());
    assert!(registry.build("openrouter").is_none());
    assert_eq!(registry.active().len(), 2);
    assert!(!registry.is_enabled("openrouter"));
    let (_, body) = send(&app, "GET", "/v1/ai-usage/latest", "").await;
    assert_eq!(providers(&body), ["claude", "codex"]);

    // Turning it on fetches right away.
    let (_, body) = send(
        &app,
        "PUT",
        "/v1/connectors/openrouter",
        r#"{"enabled":true}"#,
    )
    .await;
    assert_eq!(parse(&body)["status"], "ok");
    let (_, body) = send(&app, "GET", "/v1/ai-usage/latest", "").await;
    assert_eq!(providers(&body), ["openrouter", "claude", "codex"]);
}

#[tokio::test]
async fn invalid_changes_are_rejected_without_quoting_them() {
    let dir = temp_dir("invalid");
    let (app, registry) = app(&dir, "http://openrouter.invalid");

    for (uri, body) in [
        ("openrouter", r#"{"values":{"api_key":"secret\nsecret"}}"#),
        ("openrouter", r#"{"values":{"base_url":"http://secret"}}"#),
        ("openrouter", r#"{"values":{"api_key":["secret"]}}"#),
        ("openrouter", r#"{"secret":1}"#),
        ("litellm", r#"{"values":{"base_url":"ftp://secret"}}"#),
        (
            "litellm",
            r#"{"values":{"base_url":"http://user:secret@host"}}"#,
        ),
        // The server's LiteLLM key must not follow a URL chosen in the app.
        (
            "litellm",
            r#"{"enabled":false,"values":{"base_url":"http://elsewhere"}}"#,
        ),
    ] {
        let (status, reply) = send(&app, "PUT", &format!("/v1/connectors/{uri}"), body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(!reply.contains("secret"), "{reply}");
    }
    assert!(registry.is_enabled("litellm"));
    assert!(!dir.join("settings.json").exists());

    let (status, _) = send(&app, "PUT", "/v1/connectors/nope", "{}").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = send(
        &app,
        "PUT",
        "/v1/connectors/litellm",
        r#"{"values":{"base_url":"http://127.0.0.1:1","api_key":"own"}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        field(&parse(&body), "base_url")["value"],
        "http://127.0.0.1:1"
    );
    // Dropping the app key alone would pair the app URL with the server key.
    let (status, _) = send(
        &app,
        "PUT",
        "/v1/connectors/litellm",
        r#"{"values":{"api_key":null}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn a_damaged_settings_file_stops_the_load_without_quoting_it() {
    let dir = temp_dir("damaged");
    std::fs::write(dir.join("settings.json"), r#"{"openrouter":"secret"}"#).unwrap();
    let error = Registry::load(
        dir.join("settings.json"),
        defaults(&dir, "http://x.invalid"),
    )
    .err()
    .expect("load fails");
    assert!(!error.contains("secret"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn disconnect_removes_the_login() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("disconnect");
    let bin = dir.join("claude");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
case "$1 $2" in
"auth status")
  [ -f "$CLAUDE_CONFIG_DIR/logged-out" ] && echo '{"loggedIn":false}' || echo '{"loggedIn":true}' ;;
"auth logout") touch "$CLAUDE_CONFIG_DIR/logged-out" ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (app, registry) = app(&dir, "http://openrouter.invalid");
    registry
        .defaults()
        .codex_store
        .save_tokens(&CodexTokens::new("access", "refresh"))
        .await
        .unwrap();

    for id in ["claude", "codex"] {
        // Off, so that only the sign-out itself runs.
        let uri = format!("/v1/connectors/{id}");
        let (_, body) = send(&app, "PUT", &uri, r#"{"enabled":false}"#).await;
        assert_eq!(parse(&body)["logged_in"], true, "{id}");
        let (status, body) = send(&app, "POST", &format!("{uri}/disconnect"), "").await;
        assert_eq!(status, StatusCode::OK, "{id}");
        assert_eq!(parse(&body)["logged_in"], false, "{id}");
    }
    assert!(!dir.join("codex-auth.json").exists());

    let (status, _) = send(&app, "POST", "/v1/connectors/openrouter/disconnect", "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn apple_health_off_refuses_uploads_and_hides_but_keeps_data() {
    let dir = temp_dir("health");
    let (app, _) = app(&dir, "http://openrouter.invalid");
    let upload = json!({"measurements": [{
        "id": "a", "metric": "weight", "value": 1.5, "unit": "kg",
        "measured_at": Utc::now().to_rfc3339(),
    }]})
    .to_string();
    let (status, _) = send(&app, "POST", "/v1/uploads/health", &upload).await;
    assert_eq!(status, StatusCode::OK);

    let uri = "/v1/connectors/apple_health";
    let (_, body) = send(&app, "PUT", uri, r#"{"enabled":false}"#).await;
    let connector = parse(&body);
    assert_eq!(connector["status"], "disabled");
    assert_eq!(connector["group"], "Health");
    let (status, _) = send(&app, "POST", "/v1/uploads/health", &upload).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, body) = send(&app, "GET", "/v1/health/latest", "").await;
    assert_eq!(parse(&body)["status"], "disabled");
    assert!(parse(&body)["latest"].is_null());

    let (_, body) = send(&app, "PUT", uri, r#"{"enabled":true}"#).await;
    assert_eq!(parse(&body)["status"], "ok");
    let (_, body) = send(&app, "GET", "/v1/health/latest", "").await;
    assert_eq!(parse(&body)["latest"]["value"], 1.5);
}

#[tokio::test]
async fn litellm_is_switched_on_its_own() {
    let dir = temp_dir("litellm");
    let (app, registry) = app(&dir, "http://openrouter.invalid");
    assert!(registry.litellm().is_some());
    let uri = "/v1/connectors/litellm";
    let (_, body) = send(&app, "GET", "/v1/connectors", "").await;
    assert_eq!(parse(&body)["connectors"][3]["status"], "configured");

    let (_, body) = send(&app, "PUT", uri, r#"{"enabled":false}"#).await;
    assert_eq!(parse(&body)["status"], "disabled");
    assert!(registry.litellm().is_none());
    assert!(registry.is_enabled("codex"));
}
