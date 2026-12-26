use std::sync::{Arc, Mutex};

use axum::extract::Query;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use lios_connector_sdk::{ConnectionState, Connector, ErrorKind};
use lios_connectors::claude::{parse_claude_usage, ClaudeConnector};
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

#[test]
fn claude_utilization_is_a_percentage() {
    let values = parse_claude_usage(&fixture("claude_usage.json")).unwrap();
    assert_eq!(values.provider, "claude");
    assert_eq!(values.windows.len(), 3);

    let session = &values.windows[0];
    assert_eq!(session.label, "Current session");
    assert!((session.used_percent.unwrap() - 5.0).abs() < 1e-9);
    assert!((session.remaining_percent.unwrap() - 95.0).abs() < 1e-9);
    assert_eq!(
        session.resets_at.unwrap().to_rfc3339(),
        "2026-12-26T15:00:00+00:00"
    );

    let week = &values.windows[1];
    assert!((week.used_percent.unwrap() - 14.0).abs() < 1e-9);
    assert_eq!(
        week.resets_at.unwrap().to_rfc3339(),
        "2026-12-30T00:00:00+00:00"
    );

    let opus = &values.windows[2];
    assert_eq!(opus.label, "Opus week");
    assert_eq!(opus.scope, lios_connector_sdk::WindowScope::Model);
    assert!((opus.used_percent.unwrap() - 2.0).abs() < 1e-9);
    assert_eq!(values.spend_this_month.as_ref().unwrap().amount, 3.5);
}

#[test]
fn claude_single_digit_one_stays_one_percent() {
    let values = parse_claude_usage(&fixture("claude_usage_percent.json")).unwrap();
    // Live endpoint reports percentages: 1.0 is 1%, not a fraction that becomes 100%.
    assert!((values.windows[0].used_percent.unwrap() - 1.0).abs() < 1e-9);
    assert!((values.windows[1].used_percent.unwrap() - 100.0).abs() < 1e-9);

    let clamped = parse_claude_usage(&json!({
        "five_hour": {"utilization": 150.0, "resets_at": "2026-12-26T15:00:00Z"}
    }))
    .unwrap();
    assert!((clamped.windows[0].used_percent.unwrap() - 100.0).abs() < 1e-9);
}

#[test]
fn claude_empty_payload_is_a_parse_error() {
    let err = parse_claude_usage(&json!({})).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Parse);
}

#[test]
fn claude_reports_not_connected() {
    let c = ClaudeConnector::new();
    assert_eq!(c.connection().state, ConnectionState::NotConnected);
    assert!(c.connection().detail.unwrap().contains("not implemented"));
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
