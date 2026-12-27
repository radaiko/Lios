use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Query};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use lios_connector_sdk::{ConnectionState, Connector, ErrorKind, WindowScope};
use lios_connectors::claude::{parse_claude_usage, ClaudeCli, ClaudeConnector};
use lios_connectors::codex::{
    exchange_device_code, parse_codex_usage, poll_device_authorization, request_device_code,
    CodexAuthStore, CodexConnector, CodexEndpoints, CodexTokens, DevicePoll, CODEX_CLIENT_ID,
};
use lios_connectors::litellm_codex::{parse_litellm_page, LiteLlmCodexConnector};
use lios_connectors::openrouter::{
    completed_utc_window, parse_openrouter, parse_openrouter_activity, OpenRouterConnector,
};
use serde_json::{json, Value};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect("fixture readable"))
        .expect("fixture is JSON")
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-26T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// Serve one JSON body at every path, or a fixed status code.
async fn spawn_mock(status: u16, body: Value) -> String {
    let app = Router::new().fallback(move || {
        let body = body.clone();
        async move {
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                Json(body),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[test]
fn openrouter_parses_credits_and_key() {
    let values = parse_openrouter(
        &fixture("openrouter_credits.json"),
        &fixture("openrouter_key.json"),
    )
    .unwrap();
    assert_eq!(values.provider, "openrouter");
    assert_eq!(values.total_credits, Some(100.0));
    assert_eq!(values.total_usage, Some(12.5));
    assert_eq!(values.balance.as_ref().unwrap().amount, 87.5);
    assert_eq!(values.spend_today.as_ref().unwrap().amount, 1.25);
    // Weekly/monthly spend is replaced by request counts; key fields are not used.
    assert!(values.spend_this_week.is_none());
    assert!(values.spend_this_month.is_none());
    assert!(values.daily.is_empty());
    assert!(!values.needs_management_key);

    assert_eq!(values.windows.len(), 1);
    let w = &values.windows[0];
    assert_eq!(w.label, "API key limit");
    assert_eq!(w.used, Some(12.5));
    assert_eq!(w.limit, Some(50.0));
    assert_eq!(w.remaining, Some(37.5));
    assert!((w.used_percent.unwrap() - 25.0).abs() < 1e-9);
    assert_eq!(w.resets_text.as_deref(), Some("daily"));
}

#[test]
fn openrouter_key_without_limit_still_reports_balance() {
    let credits = json!({"data": {"total_credits": 10, "total_usage": 2}});
    let key = json!({"data": {"usage": 2, "usage_daily": 0.5}});
    let values = parse_openrouter(&credits, &key).unwrap();
    assert!(values.windows.is_empty());
    assert_eq!(values.balance.unwrap().amount, 8.0);
    assert_eq!(values.spend_today.unwrap().amount, 0.5);
    assert!(values.spend_this_month.is_none());
}

#[test]
fn openrouter_missing_credentials_field_is_a_parse_error() {
    let err = parse_openrouter(&json!({"data": {}}), &json!({"data": {}})).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
}

#[test]
fn openrouter_activity_sums_several_rows_per_day() {
    let daily = parse_openrouter_activity(&fixture("openrouter_activity.json")).unwrap();
    assert_eq!(daily.len(), 3);
    let day = |date: &str| {
        daily
            .iter()
            .find(|d| d.date == date)
            .unwrap_or_else(|| panic!("missing {date}"))
    };
    // Three rows on 2026-12-25 (4 + 3 + 1 requests; 1500 + 1100 + 150 tokens).
    assert_eq!(
        (day("2026-12-25").requests, day("2026-12-25").tokens),
        (8, 2750)
    );
    assert_eq!(
        (day("2026-12-24").requests, day("2026-12-24").tokens),
        (5, 500)
    );
    assert_eq!(
        (day("2026-12-20").requests, day("2026-12-20").tokens),
        (2, 250)
    );
    assert_eq!(
        daily.iter().map(|d| d.date.as_str()).collect::<Vec<_>>(),
        vec!["2026-12-20", "2026-12-24", "2026-12-25"]
    );
}

#[test]
fn openrouter_activity_empty_data_is_empty_not_an_error() {
    let daily = parse_openrouter_activity(&json!({"data": []})).unwrap();
    assert!(daily.is_empty());
}

#[test]
fn openrouter_activity_row_without_requests_is_a_parse_error() {
    let payload = json!({"data": [{"date": "2026-12-25", "prompt_tokens": 10}]});
    let err = parse_openrouter_activity(&payload).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
    assert!(err.message.contains("requests"), "{}", err.message);
}

#[test]
fn openrouter_activity_window_is_last_30_completed_utc_days() {
    let window = completed_utc_window(now());
    assert_eq!(window.from, "2026-11-26");
    assert_eq!(window.to, "2026-12-25");
}

const CLAUDE_USAGE: &str = "You are currently using your subscription\n\n\
Current session: 2% used · 17m of 5h · resets Dec 27 at 8:20pm (UTC)\n\
Current week (all models): 100% used · day 1 of 7 · resets Jan 2, 2027 at 10pm (UTC)\n\
Current week (Opus): <1% used\n\n\
What's contributing to your usage?\n  53%  Turn off skills you don't use\n";

#[test]
fn claude_usage_text_is_parsed() {
    let now = "2026-12-27T19:00:00Z".parse().unwrap();
    let values = parse_claude_usage(CLAUDE_USAGE, now).unwrap();
    let w = &values.windows;
    assert_eq!(w.len(), 3);
    assert_eq!(w[0].label, "Current session");
    assert_eq!(w[0].used_percent, Some(2.0));
    assert_eq!(
        w[0].resets_at,
        Some("2026-12-27T20:20:00Z".parse().unwrap())
    );
    assert_eq!(w[1].label, "Current week");
    assert_eq!(w[1].remaining_percent, Some(0.0));
    assert_eq!(
        w[1].resets_at,
        Some("2027-01-02T22:00:00Z".parse().unwrap())
    );
    assert_eq!(w[2].used_percent, Some(1.0));
    assert_eq!(w[2].scope, WindowScope::Model);
}

#[test]
fn claude_text_without_usage_lines_is_a_parse_error() {
    let err = parse_claude_usage("Total cost: $0.00", chrono::Utc::now()).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
}

#[test]
fn claude_without_the_cli_is_not_connected() {
    let c = ClaudeConnector::new(ClaudeCli::new("/nonexistent/claude", std::env::temp_dir()));
    assert_eq!(c.connection().state, ConnectionState::NotConnected);
}

#[test]
fn litellm_parses_metrics_under_each_model_and_ignores_other_models() {
    let page = parse_litellm_page(&fixture("litellm_activity_page1.json")).unwrap();
    assert!(page.has_more, "metadata has_more is followed");
    assert_eq!(page.days.len(), 3);
    let day = |date: &str| {
        page.days
            .iter()
            .find(|d| d.date == date)
            .unwrap_or_else(|| panic!("missing {date}"))
    };
    assert_eq!(
        (day("2026-12-20").requests, day("2026-12-20").tokens),
        (2, 400)
    );
    assert_eq!(
        (day("2026-12-25").requests, day("2026-12-25").tokens),
        (5, 400)
    );
    assert_eq!(
        (day("2026-12-26").requests, day("2026-12-26").tokens),
        (3, 220)
    );

    let page2 = parse_litellm_page(&fixture("litellm_activity_page2.json")).unwrap();
    assert!(!page2.has_more);
    assert_eq!(page2.days.len(), 1);
    assert_eq!(
        (
            page2.days[0].date.as_str(),
            page2.days[0].requests,
            page2.days[0].tokens
        ),
        ("2026-11-28", 1, 120)
    );
}

#[test]
fn litellm_chatgpt_entry_without_readable_metrics_is_a_parse_error() {
    // Old/wrong shape (numbers directly on the entry, no metrics object): must not be 0.
    let no_metrics = json!({
        "results": [{
            "date": "2026-12-26",
            "breakdown": {"models": {
                "chatgpt/gpt-5": {"requests": 3, "tokens": 220}
            }}
        }],
        "metadata": {"page": 1, "total_pages": 1, "has_more": false}
    });
    let err = parse_litellm_page(&no_metrics).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
    assert!(err.message.contains("metrics"), "{}", err.message);

    let no_requests = json!({
        "results": [{
            "date": "2026-12-26",
            "breakdown": {"models": {
                "chatgpt/gpt-5": {"metrics": {"total_tokens": 220}}
            }}
        }]
    });
    let err = parse_litellm_page(&no_requests).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
    assert!(err.message.contains("api_requests"), "{}", err.message);

    // Non-chatgpt entries are ignored even without metrics.
    let other = json!({
        "results": [{
            "date": "2026-12-26",
            "breakdown": {"models": {
                "claude-sonnet": {"requests": 5}
            }}
        }]
    });
    assert!(parse_litellm_page(&other).unwrap().days.is_empty());
}

#[test]
fn litellm_reports_not_connected_without_env() {
    let c = LiteLlmCodexConnector::new(None, None);
    assert_eq!(c.connection().state, ConnectionState::NotConnected);
    let c = LiteLlmCodexConnector::new(Some("http://x".into()), None);
    assert_eq!(c.connection().state, ConnectionState::NotConnected);
    let c = LiteLlmCodexConnector::new(Some("http://x".into()), Some("k".into()));
    assert_eq!(c.connection().state, ConnectionState::Ready);
}

#[tokio::test]
async fn openrouter_fetch_reads_credits_key_and_activity() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/credits",
            get({
                let seen = seen.clone();
                move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        seen.lock().unwrap().push(("credits".into(), auth));
                        Json(fixture("openrouter_credits.json"))
                    }
                }
            }),
        )
        .route(
            "/key",
            get({
                let seen = seen.clone();
                move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        seen.lock().unwrap().push(("key".into(), auth));
                        Json(fixture("openrouter_key.json"))
                    }
                }
            }),
        )
        .route(
            "/activity",
            get({
                let seen = seen.clone();
                move |headers: axum::http::HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        seen.lock().unwrap().push(("activity".into(), auth));
                        Json(fixture("openrouter_activity.json"))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let connector = OpenRouterConnector::new(
        Some("test-key".into()),
        Some("mgmt-key".into()),
        Some(format!("http://{addr}")),
    );
    assert!(connector.connection().is_ready());
    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();
    assert_eq!(values.balance.unwrap().amount, 87.5);
    assert!(!values.needs_management_key);
    assert_eq!(values.daily.len(), 3);
    let day = values
        .daily
        .iter()
        .find(|d| d.date == "2026-12-25")
        .unwrap();
    assert_eq!(day.requests, 8);
    let window = values.daily_window.unwrap();
    assert_eq!(window.from, "2026-11-26");
    assert_eq!(window.to, "2026-12-25");

    // The management key is only sent to /activity; the normal key does the rest.
    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&("credits".into(), "Bearer test-key".into())));
    assert!(seen.contains(&("key".into(), "Bearer test-key".into())));
    assert!(seen.contains(&("activity".into(), "Bearer mgmt-key".into())));
    assert!(!seen.contains(&("activity".into(), "Bearer test-key".into())));
}

#[tokio::test]
async fn openrouter_without_management_key_keeps_other_values() {
    let app = Router::new()
        .route(
            "/credits",
            get(|| async { Json(fixture("openrouter_credits.json")) }),
        )
        .route(
            "/key",
            get(|| async { Json(fixture("openrouter_key.json")) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let connector = OpenRouterConnector::new(
        Some("test-key".into()),
        None,
        Some(format!("http://{addr}")),
    );
    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();
    assert_eq!(values.balance.unwrap().amount, 87.5);
    assert_eq!(values.spend_today.unwrap().amount, 1.25);
    assert!(values.needs_management_key);
    assert!(values.daily.is_empty());
    assert!(values.daily_window.is_none());
}

#[tokio::test]
async fn openrouter_activity_403_needs_management_key() {
    let app = Router::new()
        .route(
            "/credits",
            get(|| async { Json(fixture("openrouter_credits.json")) }),
        )
        .route(
            "/key",
            get(|| async { Json(fixture("openrouter_key.json")) }),
        )
        .route(
            "/activity",
            get(|| async {
                (
                    axum::http::StatusCode::FORBIDDEN,
                    Json(json!({"error": "management key required"})),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let connector = OpenRouterConnector::new(
        Some("test-key".into()),
        Some("wrong-key".into()),
        Some(format!("http://{addr}")),
    );
    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();
    assert!(values.needs_management_key);
    assert_eq!(values.balance.unwrap().amount, 87.5);
    assert_eq!(values.windows.len(), 1);
    assert!(values.daily.is_empty());
    assert!(values.daily_window.is_none());
}

#[tokio::test]
async fn openrouter_403_is_a_forbidden_error() {
    let base = spawn_mock(403, json!({"error": {"message": "no"}})).await;
    let connector = OpenRouterConnector::new(Some("test-key".into()), None, Some(base));
    let err = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Forbidden);
    assert_eq!(err.status, Some(403));
}

#[tokio::test]
async fn openrouter_without_key_is_not_connected() {
    let connector = OpenRouterConnector::new(None, None, None);
    assert_eq!(connector.connection().state, ConnectionState::NotConnected);
}

#[tokio::test]
async fn litellm_401_and_403_are_failed_with_endpoint_hint() {
    for status in [401u16, 403u16] {
        let base = spawn_mock(status, json!({"error": "denied"})).await;
        let connector = LiteLlmCodexConnector::new(Some(base), Some("test-key".into()));
        let err = connector
            .fetch(&reqwest::Client::new(), now())
            .await
            .unwrap_err();
        assert_eq!(err.status, Some(status));
        assert!(matches!(
            err.kind,
            ErrorKind::Unauthorized | ErrorKind::Forbidden
        ));
        assert!(
            err.message.contains("/user/daily/activity"),
            "message names the endpoint: {}",
            err.message
        );
    }
}

#[tokio::test]
async fn litellm_fetches_30_days_and_follows_all_pages() {
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_for_handler = seen.clone();
    let app = Router::new().route(
        "/user/daily/activity",
        get(
            move |Query(params): Query<std::collections::HashMap<String, String>>| {
                let seen = seen_for_handler.clone();
                async move {
                    let page = params.get("page").cloned().unwrap_or_default();
                    seen.lock().unwrap().push((
                        params.get("start_date").cloned().unwrap_or_default(),
                        params.get("end_date").cloned().unwrap_or_default(),
                        page.clone(),
                    ));
                    if page == "2" {
                        Json(fixture("litellm_activity_page2.json"))
                    } else {
                        Json(fixture("litellm_activity_page1.json"))
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let connector = LiteLlmCodexConnector::new(Some(format!("http://{addr}")), Some("k".into()));
    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();

    // 30-day window ending on 2026-12-26.
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "followed page 1 and page 2");
    assert_eq!(
        requests[0],
        (
            "2026-11-27".to_string(),
            "2026-12-26".to_string(),
            "1".to_string()
        )
    );
    assert_eq!(
        requests[1],
        (
            "2026-11-27".to_string(),
            "2026-12-26".to_string(),
            "2".to_string()
        )
    );

    // Days from both pages, merged.
    assert_eq!(values.daily.len(), 4);
    let day = |date: &str| {
        values
            .daily
            .iter()
            .find(|d| d.date == date)
            .unwrap_or_else(|| panic!("missing {date}"))
    };
    assert_eq!(
        (day("2026-11-28").requests, day("2026-11-28").tokens),
        (1, 120)
    );
    assert_eq!(
        (day("2026-12-25").requests, day("2026-12-25").tokens),
        (5, 400)
    );
    assert_eq!(
        (day("2026-12-26").requests, day("2026-12-26").tokens),
        (3, 220)
    );
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lios-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn jwt_with_exp(exp: i64, account_id: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let payload = serde_json::json!({
        "exp": exp,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id,
            "chatgpt_data_residency": "us"
        }
    });
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    format!("{header}.{payload}.sig")
}

#[test]
fn codex_parses_usage_fixture_available_windows_and_plan() {
    let values = parse_codex_usage(&fixture("codex_usage.json")).unwrap();
    assert_eq!(values.provider, "codex");
    assert_eq!(values.plan.as_deref(), Some("Plus"));
    assert_eq!(values.windows.len(), 2);

    let session = &values.windows[0];
    assert_eq!(session.label, "5-hour");
    assert!((session.used_percent.unwrap() - 12.0).abs() < 1e-9);
    assert!((session.remaining_percent.unwrap() - 88.0).abs() < 1e-9);
    assert_eq!(
        session.resets_at.unwrap().to_rfc3339(),
        "2026-12-26T17:00:00+00:00"
    );

    let weekly = &values.windows[1];
    assert_eq!(weekly.label, "Weekly");
    assert!((weekly.used_percent.unwrap() - 37.5).abs() < 1e-9);
    assert!((weekly.remaining_percent.unwrap() - 62.5).abs() < 1e-9);
    assert_eq!(
        weekly.resets_at.unwrap().to_rfc3339(),
        "2026-12-30T00:00:00+00:00"
    );
}

#[test]
fn codex_usage_never_fabricates_percent_on_empty_or_broken_payload() {
    for payload in [
        json!({}),
        json!({"rate_limit": {}}),
        json!({"rate_limit": {"primary_window": {}}}),
        json!({"rate_limit": {"primary_window": {"used_percent": -1.0}}}),
        json!({"rate_limit": {"primary_window": {"used_percent": "12"}}}),
    ] {
        let err = parse_codex_usage(&payload).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Parse, "payload {payload}");
    }
}

#[test]
fn codex_usage_labels_by_duration_and_accepts_numeric_reset() {
    let payload = json!({
        "plan_type": "self_serve_business_usage_based",
        "rate_limit": {
            "primary_window": {
                "used_percent": 5.0,
                "reset_at": 1798300000,
                "limit_window_seconds": 604800
            }
        }
    });
    let values = parse_codex_usage(&payload).unwrap();
    assert_eq!(
        values.plan.as_deref(),
        Some("Self Serve Business Usage Based")
    );
    assert_eq!(values.windows.len(), 1);
    let window = &values.windows[0];
    assert_eq!(window.label, "Weekly");
    assert_eq!(
        window.resets_at.unwrap(),
        DateTime::from_timestamp(1798300000, 0).unwrap()
    );
}

#[tokio::test]
async fn codex_connector_not_connected_without_token_file() {
    let dir = temp_dir("codex-missing");
    let store = CodexAuthStore::new(dir.join("codex-auth.json"));
    let connector = CodexConnector::new(store, None);
    assert_eq!(connector.connection().state, ConnectionState::NotConnected);
    let err = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotConnected);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn codex_fetch_uses_oauth_token_headers_and_records_litellm_daily() {
    let dir = temp_dir("codex-fetch");
    let access = jwt_with_exp(2_000_000_000, "acct-fixture");
    let store = CodexAuthStore::new(dir.join("codex-auth.json"));
    store
        .save_tokens(&CodexTokens::new(access.clone(), "refresh-fixture"))
        .await
        .unwrap();

    let seen_usage: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_usage_handler = seen_usage.clone();
    let app = Router::new()
        .route(
            "/backend-api/wham/usage",
            get(move |headers: axum::http::HeaderMap| {
                let seen = seen_usage_handler.clone();
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let account = headers
                        .get("chatgpt-account-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let residency = headers
                        .get("x-openai-internal-codex-residency")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push((auth, account, residency));
                    Json(fixture("codex_usage.json"))
                }
            }),
        )
        .route(
            "/user/daily/activity",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params.get("page").map(String::as_str) == Some("2") {
                    Json(fixture("litellm_activity_page2.json"))
                } else {
                    Json(fixture("litellm_activity_page1.json"))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base = format!("http://{addr}");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let litellm = LiteLlmCodexConnector::new(Some(base), Some("litellm-key".into()));
    let connector = CodexConnector::with_endpoints(store, Some(litellm), endpoints);
    assert!(connector.connection().is_ready());

    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();
    assert_eq!(values.plan.as_deref(), Some("Plus"));
    assert_eq!(values.windows.len(), 2);
    assert!(!values.daily.is_empty());
    assert_eq!(
        values
            .daily
            .iter()
            .find(|d| d.date == "2026-12-25")
            .unwrap()
            .requests,
        5
    );
    let seen = seen_usage.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec![(
            format!("Bearer {access}"),
            "acct-fixture".to_string(),
            "us".to_string()
        )]
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn codex_refresh_rotates_refresh_token_atomically_with_0600() {
    let dir = temp_dir("codex-refresh");
    let expired = jwt_with_exp(1_000_000_000, "acct-old");
    let fresh = jwt_with_exp(2_000_000_000, "acct-fixture");
    let path = dir.join("codex-auth.json");
    let store = CodexAuthStore::new(&path);
    store
        .save_tokens(&CodexTokens::new(expired, "old-refresh-token"))
        .await
        .unwrap();

    let seen_form: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_usage: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let form_handler = seen_form.clone();
    let usage_handler = seen_usage.clone();
    let fresh_for_token = fresh.clone();
    let app = Router::new()
        .route(
            "/oauth/token",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let seen = form_handler.clone();
                let fresh = fresh_for_token.clone();
                async move {
                    seen.lock().unwrap().push(form);
                    Json(json!({
                        "access_token": fresh,
                        "refresh_token": "new-refresh-token",
                        "expires_in": 3600
                    }))
                }
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(move |headers: axum::http::HeaderMap| {
                let seen = usage_handler.clone();
                async move {
                    *seen.lock().unwrap() = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    Json(fixture("codex_usage.json"))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base = format!("http://{addr}");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let connector = CodexConnector::with_endpoints(store, None, endpoints);
    let values = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap();
    assert_eq!(values.windows.len(), 2);

    let forms = seen_form.lock().unwrap().clone();
    assert_eq!(forms.len(), 1);
    assert_eq!(
        forms[0].get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        forms[0].get("refresh_token").map(String::as_str),
        Some("old-refresh-token")
    );
    assert_eq!(
        forms[0].get("client_id").map(String::as_str),
        Some(CODEX_CLIENT_ID)
    );
    assert_eq!(*seen_usage.lock().unwrap(), format!("Bearer {fresh}"));

    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("new-refresh-token"), "rotated token stored");
    assert!(!raw.contains("old-refresh-token"), "spent token replaced");
    assert!(!raw.contains("\"tokens\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "token file must be 0600");
    }
    let entries = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(entries, 1, "no temporary files left behind");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn codex_rejected_refresh_becomes_not_connected_and_clears_tokens() {
    let dir = temp_dir("codex-rejected");
    let path = dir.join("codex-auth.json");
    let store = CodexAuthStore::new(&path);
    store
        .save_tokens(&CodexTokens::new(
            jwt_with_exp(1_000_000_000, "acct-old"),
            "spent-refresh",
        ))
        .await
        .unwrap();
    let app = Router::new().route(
        "/oauth/token",
        post(|| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let connector = CodexConnector::with_endpoints(store, None, endpoints);
    let err = connector
        .fetch(&reqwest::Client::new(), now())
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotConnected);
    assert!(!path.exists());
    assert_eq!(connector.connection().state, ConnectionState::NotConnected);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn codex_device_flow_helpers_poll_then_exchange() {
    let claims = jwt_with_exp(2_000_000_000, "acct-fixture");
    let poll_count = Arc::new(AtomicUsize::new(0));
    let poll_handler = poll_count.clone();
    let seen_exchange: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let exchange_handler = seen_exchange.clone();
    let claims_for_exchange = claims.clone();
    let app = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["client_id"], CODEX_CLIENT_ID);
                Json(fixture("codex_device_usercode.json"))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(move |Json(body): Json<Value>| {
                let count = poll_handler.clone();
                async move {
                    assert_eq!(body["device_auth_id"], "device-fixture-1");
                    assert_eq!(body["user_code"], "ABCD-1234");
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        (
                            axum::http::StatusCode::FORBIDDEN,
                            Json(json!({"error": "pending"})),
                        )
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            Json(fixture("codex_device_token.json")),
                        )
                    }
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let seen = exchange_handler.clone();
                let access = claims_for_exchange.clone();
                async move {
                    seen.lock().unwrap().push(form);
                    Json(json!({
                        "access_token": access,
                        "refresh_token": "refresh-from-login"
                    }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let http = reqwest::Client::new();

    let device = request_device_code(&http, &endpoints).await.unwrap();
    assert_eq!(device.device_auth_id, "device-fixture-1");
    assert_eq!(device.user_code, "ABCD-1234");
    assert_eq!(device.verification_url, format!("{base}/codex/device"));
    assert_eq!(device.interval_seconds, 5);
    assert_eq!(device.expires_in_seconds, 900);

    assert_eq!(
        poll_device_authorization(&http, &endpoints, &device.device_auth_id, &device.user_code)
            .await
            .unwrap(),
        DevicePoll::Pending
    );
    let authorized =
        poll_device_authorization(&http, &endpoints, &device.device_auth_id, &device.user_code)
            .await
            .unwrap();
    let DevicePoll::Authorized {
        authorization_code,
        code_verifier,
    } = authorized
    else {
        panic!("expected authorization");
    };
    assert_eq!(authorization_code, "code-fixture-1");
    assert_eq!(code_verifier, "verifier-fixture-1");

    let tokens = exchange_device_code(&http, &endpoints, &authorization_code, &code_verifier)
        .await
        .unwrap();
    let dir = temp_dir("codex-exchange");
    let path = dir.join("codex-auth.json");
    let store = CodexAuthStore::new(&path);
    store.save_tokens(&tokens).await.unwrap();
    assert!(store.has_tokens());

    let forms = seen_exchange.lock().unwrap().clone();
    assert_eq!(forms.len(), 1);
    assert_eq!(
        forms[0].get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        forms[0].get("code").map(String::as_str),
        Some("code-fixture-1")
    );
    assert_eq!(
        forms[0].get("redirect_uri").map(String::as_str),
        Some(format!("{base}/deviceauth/callback").as_str())
    );
    assert_eq!(
        forms[0].get("code_verifier").map(String::as_str),
        Some("verifier-fixture-1")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn claude_usage_reads_reset_times_in_the_local_zone() {
    let now = "2026-12-27T18:00:00Z".parse().unwrap();
    let values = lios_connectors::claude::parse_claude_usage(
        "Current session: 28% used \u{b7} 1h 58m of 5h \u{b7} resets Dec 27, 9:20pm (Europe/Vienna)\n\
         Current week (all models): 6% used \u{b7} day 1 of 7 \u{b7} resets Jan 2, 2027, 11pm (Europe/Vienna)",
        now,
    )
    .unwrap();
    let resets: Vec<String> = values
        .windows
        .iter()
        .map(|w| w.resets_at.expect("reset time").to_rfc3339())
        .collect();
    assert_eq!(
        resets,
        ["2026-12-27T20:20:00+00:00", "2027-01-02T22:00:00+00:00"]
    );
}
