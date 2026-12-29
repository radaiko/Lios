use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Json;
use axum::http::{Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connector_sdk::{Connector, Money, ProviderValues, UsageWindow};
use lios_connectors::codex::{CodexTokens, CODEX_CLIENT_ID};
use lios_connectors::{
    ClaudeCli, ClaudeConnector, CodexAuthStore, CodexConnector, CodexEndpoints,
    LiteLlmCodexConnector,
};
use lios_server::api::{build_latest, router, AppState};
use lios_server::claude_connect::ClaudeConnectManager;
use lios_server::codex_connect::CodexConnectManager;
use lios_server::health;
use lios_server::scheduler;
use lios_server::store::{NewHealthMeasurement, Store};
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../connectors/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture readable"))
        .expect("fixture is JSON")
}

fn unique_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lios-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Mock for the LiteLLM activity pages plus a Codex usage endpoint that answers with
/// `usage_status` and an OAuth token endpoint that rejects refresh tokens with 400.
async fn spawn_codex_mock(usage_status: u16) -> String {
    let app = Router::new()
        .route(
            "/user/daily/activity",
            get(|uri: axum::http::Uri| async move {
                let page2 = uri
                    .query()
                    .map(|q| q.split('&').any(|part| part == "page=2"))
                    .unwrap_or(false);
                if page2 {
                    Json(fixture("litellm_activity_page2.json"))
                } else {
                    Json(fixture("litellm_activity_page1.json"))
                }
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(move || async move {
                (
                    StatusCode::from_u16(usage_status).unwrap(),
                    Json(json!({"error": "usage failure"})),
                )
            }),
        )
        .route(
            "/oauth/token",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant"})),
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn openrouter_values(total_usage: f64, total_credits: f64) -> ProviderValues {
    ProviderValues {
        provider: "openrouter".to_string(),
        total_usage: Some(total_usage),
        total_credits: Some(total_credits),
        balance: Some(Money {
            amount: total_credits - total_usage,
            currency: "usd".to_string(),
        }),
        ..Default::default()
    }
}

fn state(store: Arc<Store>) -> AppState {
    state_in_tz(store, Tz::UTC)
}

fn state_in_tz(store: Arc<Store>, tz: Tz) -> AppState {
    AppState::new(store, TOKEN.to_string(), Duration::from_secs(1800), tz)
}

#[tokio::test]
async fn latest_requires_bearer_token() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/ai-usage/latest")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/ai-usage/latest")
                .header("Authorization", "Bearer wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn healthz_is_open() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn latest_serves_stored_snapshot() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let fetched = Utc::now();
    store
        .record(
            "openrouter",
            fetched,
            "ok",
            None,
            Some(&openrouter_values(12.5, 100.0)),
        )
        .unwrap();
    store
        .record(
            "claude",
            fetched,
            "not_connected",
            Some("not implemented"),
            None,
        )
        .unwrap();

    let app = router(state(store));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/ai-usage/latest")
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let sources = body["sources"].as_array().unwrap();
    let openrouter = sources
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    assert_eq!(openrouter["status"], "ok");
    assert_eq!(openrouter["values"]["balance"]["amount"], 87.5);
    assert_eq!(openrouter["fetched_at"], fetched.to_rfc3339());

    let claude = sources.iter().find(|s| s["provider"] == "claude").unwrap();
    assert_eq!(claude["status"], "not_connected");
    assert!(claude["values"].is_null());

    let codex = sources.iter().find(|s| s["provider"] == "codex").unwrap();
    assert_eq!(codex["status"], "pending");
}

#[test]
fn old_snapshot_is_stale_not_zero() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let st = state(store.clone());
    let old = ts("2026-12-26T10:00:00Z");
    store
        .record(
            "openrouter",
            old,
            "ok",
            None,
            Some(&openrouter_values(12.5, 100.0)),
        )
        .unwrap();
    let body = build_latest(&st, ts("2026-12-26T12:00:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    assert_eq!(openrouter["status"], "stale");
    assert_eq!(openrouter["values"]["balance"]["amount"], 87.5);
}

#[test]
fn failed_fetch_keeps_last_values_and_reports_failed() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let st = state(store.clone());
    let good_at = ts("2026-12-26T11:45:00Z");
    let fail_at = ts("2026-12-26T12:00:00Z");
    store
        .record(
            "openrouter",
            good_at,
            "ok",
            None,
            Some(&openrouter_values(12.5, 100.0)),
        )
        .unwrap();
    store
        .record(
            "openrouter",
            fail_at,
            "failed",
            Some("OpenRouter /credits: HTTP 401"),
            None,
        )
        .unwrap();

    let body = build_latest(&st, ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    assert_eq!(openrouter["status"], "failed");
    assert_eq!(openrouter["error"], "OpenRouter /credits: HTTP 401");
    assert_eq!(openrouter["last_attempt_at"], fail_at.to_rfc3339());
    // Last good values are still shown, labelled by their own fetched_at.
    assert_eq!(openrouter["fetched_at"], good_at.to_rfc3339());
    assert_eq!(openrouter["values"]["balance"]["amount"], 87.5);
}

#[test]
fn failed_without_any_good_snapshot_has_no_values() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let st = state(store.clone());
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "failed",
            Some("HTTP 500"),
            None,
        )
        .unwrap();
    let body = build_latest(&st, ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    assert_eq!(openrouter["status"], "failed");
    assert!(openrouter["values"].is_null());
}

#[test]
fn openrouter_account_spend_is_diff_of_total_usage() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let st = state(store.clone());
    // Baseline before month start.
    store
        .record(
            "openrouter",
            ts("2026-11-30T23:50:00Z"),
            "ok",
            None,
            Some(&openrouter_values(10.0, 100.0)),
        )
        .unwrap();
    // Last snapshot before today's UTC midnight: today's baseline.
    store
        .record(
            "openrouter",
            ts("2026-12-25T23:50:00Z"),
            "ok",
            None,
            Some(&openrouter_values(11.9, 100.0)),
        )
        .unwrap();
    store
        .record(
            "openrouter",
            ts("2026-12-26T11:45:00Z"),
            "ok",
            None,
            Some(&openrouter_values(12.0, 100.0)),
        )
        .unwrap();
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(13.5, 100.0)),
        )
        .unwrap();

    let body = build_latest(&st, ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    let today = &openrouter["derived"]["account_spend_today"];
    assert_eq!(today["amount"], 1.6);
    assert_eq!(today["baseline_at"], "2026-12-25T23:50:00+00:00");
    assert_eq!(today["approximate"], true);
    // Monthly spend was replaced by request counts, which need stored daily history.
    assert!(openrouter["derived"]["requests_month"].is_null());
    assert!(openrouter["derived"]["requests_week"].is_null());
}

#[test]
fn spend_is_null_when_only_one_snapshot_exists() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let st = state(store.clone());
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(12.0, 100.0)),
        )
        .unwrap();
    let body = build_latest(&st, ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    assert!(openrouter["derived"]["account_spend_today"].is_null());
    assert!(openrouter["derived"]["requests_week"].is_null());
    assert!(openrouter["derived"]["requests_month"].is_null());
}

#[test]
fn history_is_append_only_at_the_database_level() {
    let dir = std::env::temp_dir().join(format!("lios-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lios.db");
    let store = Store::open(&path).unwrap();
    let id = store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(1.0, 2.0)),
        )
        .unwrap();
    drop(store);

    let conn = rusqlite::Connection::open(&path).unwrap();
    let update = conn.execute(
        "UPDATE snapshots SET outcome = 'failed' WHERE id = ?1",
        [id],
    );
    assert!(update.is_err(), "UPDATE must be rejected by trigger");
    let delete = conn.execute("DELETE FROM snapshots WHERE id = ?1", [id]);
    assert!(delete.is_err(), "DELETE must be rejected by trigger");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn history_endpoint_returns_snapshots() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(1.0, 2.0)),
        )
        .unwrap();
    let app = router(state(store));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/ai-usage/history?provider=openrouter&limit=10")
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["snapshots"].as_array().unwrap().len(), 1);
}

fn codex_values(days: &[(&str, u64, u64)]) -> ProviderValues {
    ProviderValues {
        provider: "codex".to_string(),
        daily: days
            .iter()
            .map(|(date, requests, tokens)| lios_connector_sdk::DailyUsage {
                date: (*date).to_string(),
                requests: *requests,
                tokens: *tokens,
            })
            .collect(),
        ..Default::default()
    }
}

#[test]
fn openrouter_day_and_month_boundaries_follow_timezone() {
    // 23:15 UTC on Dec 26 is already Dec 27 00:15 in Europe/Vienna (UTC+1 in December).
    let store = Arc::new(Store::open_in_memory().unwrap());
    for (at, total) in [
        ("2026-12-26T10:00:00Z", 11.0),
        ("2026-12-26T22:50:00Z", 12.0),
        ("2026-12-26T23:10:00Z", 13.0),
    ] {
        store
            .record(
                "openrouter",
                ts(at),
                "ok",
                None,
                Some(&openrouter_values(total, 100.0)),
            )
            .unwrap();
    }
    let now = ts("2026-12-26T23:15:00Z");

    let utc = build_latest(&state_in_tz(store.clone(), Tz::UTC), now).unwrap();
    let utc_src = utc["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    // UTC day started at 00:00Z; earliest snapshot in the day is 10:00Z (11.0) -> 2.0.
    assert_eq!(utc_src["derived"]["account_spend_today"]["amount"], 2.0);
    assert_eq!(
        utc_src["derived"]["account_spend_today"]["baseline_at"],
        "2026-12-26T10:00:00+00:00"
    );

    let vienna: Tz = "Europe/Vienna".parse().unwrap();
    let local = build_latest(&state_in_tz(store.clone(), vienna), now).unwrap();
    let local_src = local["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    // Vienna day started at 23:00Z; last snapshot before it is 22:50Z (12.0) -> 1.0.
    assert_eq!(local_src["derived"]["account_spend_today"]["amount"], 1.0);
    assert_eq!(
        local_src["derived"]["account_spend_today"]["baseline_at"],
        "2026-12-26T22:50:00+00:00"
    );
    assert_eq!(
        local_src["derived"]["account_spend_today"]["approximate"],
        true
    );
}

fn day(date: &str, requests: u64, tokens: u64) -> lios_connector_sdk::DailyUsage {
    lios_connector_sdk::DailyUsage {
        date: date.to_string(),
        requests,
        tokens,
    }
}

#[test]
fn openrouter_requests_week_and_month_from_daily_history() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(12.0, 100.0)),
        )
        .unwrap();
    store
        .upsert_daily(
            "openrouter",
            &[
                day("2026-11-15", 99, 1),
                day("2026-12-01", 10, 100),
                day("2026-12-19", 1, 10),
                day("2026-12-20", 2, 20),
                day("2026-12-25", 5, 50),
                day("2026-12-26", 500, 5000),
            ],
        )
        .unwrap();
    store
        .upsert_daily_coverage("openrouter", "2026-11-26", "2026-12-25")
        .unwrap();

    let body = build_latest(&state(store), ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    let derived = &openrouter["derived"];
    assert_eq!(derived["needs_management_key"], false);

    // Last 7 completed UTC days: 2026-12-19 .. 2026-12-25; today is excluded.
    let week = &derived["requests_week"];
    assert_eq!(week["from"], "2026-12-19");
    assert_eq!(week["to"], "2026-12-25");
    assert_eq!(week["requests"], 8);

    // Current UTC calendar month, completed days only (2026-12-01 .. 2026-12-25).
    let month = &derived["requests_month"];
    assert_eq!(month["from"], "2026-12-01");
    assert_eq!(month["to"], "2026-12-25");
    assert_eq!(month["requests"], 18);
    assert_eq!(month["complete"], true);
}

#[test]
fn openrouter_month_requests_incomplete_when_first_days_missing() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&openrouter_values(12.0, 100.0)),
        )
        .unwrap();
    store
        .upsert_daily(
            "openrouter",
            &[day("2026-12-10", 7, 70), day("2026-12-25", 3, 30)],
        )
        .unwrap();
    store
        .upsert_daily_coverage("openrouter", "2026-12-10", "2026-12-25")
        .unwrap();

    let body = build_latest(&state(store), ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    let derived = &openrouter["derived"];
    assert_eq!(derived["requests_week"]["requests"], 3);
    let month = &derived["requests_month"];
    assert_eq!(month["requests"], 10);
    assert_eq!(month["complete"], false);
}

#[test]
fn openrouter_requests_need_management_key_not_zero() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut values = openrouter_values(12.0, 100.0);
    values.needs_management_key = true;
    store
        .record(
            "openrouter",
            ts("2026-12-26T12:00:00Z"),
            "ok",
            None,
            Some(&values),
        )
        .unwrap();

    let body = build_latest(&state(store), ts("2026-12-26T12:01:00Z")).unwrap();
    let openrouter = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "openrouter")
        .unwrap();
    // Other values keep working and the counts are null, never 0.
    assert_eq!(openrouter["values"]["balance"]["amount"], 88.0);
    let derived = &openrouter["derived"];
    assert_eq!(derived["needs_management_key"], true);
    assert!(derived["requests_week"].is_null());
    assert!(derived["requests_month"].is_null());
}

#[test]
fn openrouter_daily_upsert_keeps_days_that_drop_out_of_window() {
    let store = Store::open_in_memory().unwrap();
    store
        .upsert_daily("openrouter", &[day("2026-11-01", 4, 40)])
        .unwrap();
    // A later fetch only covers the last 30 days, but the older day stays stored.
    store
        .upsert_daily(
            "openrouter",
            &[day("2026-11-01", 6, 60), day("2026-12-25", 2, 20)],
        )
        .unwrap();
    store
        .upsert_daily_coverage("openrouter", "2026-11-26", "2026-12-25")
        .unwrap();
    store
        .upsert_daily_coverage("openrouter", "2026-11-27", "2026-12-26")
        .unwrap();

    assert_eq!(
        store
            .daily_sum("openrouter", "2026-11-01", "2026-11-01")
            .unwrap(),
        (6, 60)
    );
    assert_eq!(
        store.daily_coverage("openrouter").unwrap().unwrap(),
        ("2026-11-26".to_string(), "2026-12-26".to_string())
    );
}

#[test]
fn codex_daily_merges_snapshots_latest_reading_wins() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .record(
            "codex",
            ts("2026-12-26T10:00:00Z"),
            "ok",
            None,
            Some(&codex_values(&[
                ("2026-12-24", 1, 100),
                ("2026-12-25", 2, 200),
                ("2026-12-26", 9, 900),
            ])),
        )
        .unwrap();
    store
        .record(
            "codex",
            ts("2026-12-26T11:00:00Z"),
            "ok",
            None,
            Some(&codex_values(&[
                ("2026-12-20", 1, 50),
                ("2026-12-25", 3, 300),
                ("2026-12-26", 4, 400),
            ])),
        )
        .unwrap();

    let body = build_latest(&state(store), ts("2026-12-26T12:00:00Z")).unwrap();
    let codex = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    let derived = &codex["derived"];
    let daily = derived["daily"].as_array().unwrap();
    assert_eq!(daily.len(), 4);
    assert_eq!(
        daily
            .iter()
            .map(|d| d["date"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["2026-12-20", "2026-12-24", "2026-12-25", "2026-12-26"]
    );
    // Latest snapshot wins for 12-25 and 12-26; older dates survive from earlier snapshots.
    assert_eq!(daily[2]["requests"], 3);
    assert_eq!(daily[2]["tokens"], 300);
    assert_eq!(daily[3]["requests"], 4);
    assert_eq!(daily[3]["tokens"], 400);

    assert_eq!(derived["today"]["date"], "2026-12-26");
    assert_eq!(derived["today"]["requests"], 4);
    assert_eq!(derived["today"]["tokens"], 400);
    assert_eq!(derived["last_7_days"]["from"], "2026-12-20");
    assert_eq!(derived["last_7_days"]["to"], "2026-12-26");
    assert_eq!(derived["last_7_days"]["requests"], 9);
    assert_eq!(derived["last_7_days"]["tokens"], 850);
}

#[test]
fn codex_today_uses_configured_timezone_and_is_null_without_data() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    store
        .record(
            "codex",
            ts("2026-12-26T22:00:00Z"),
            "ok",
            None,
            Some(&codex_values(&[("2026-12-26", 4, 400)])),
        )
        .unwrap();
    let vienna: Tz = "Europe/Vienna".parse().unwrap();
    // 23:15 UTC Dec 26 is Dec 27 00:15 in Vienna: no data for Dec 27 -> null, not 0.
    let body = build_latest(&state_in_tz(store, vienna), ts("2026-12-26T23:15:00Z")).unwrap();
    let codex = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert!(codex["derived"]["today"].is_null());
    assert!(codex["derived"]["last_7_days"]["requests"] == 4);
}

#[test]
fn not_connected_keeps_old_values_under_stale_rules() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let old_values = ProviderValues {
        provider: "codex".to_string(),
        plan: Some("Plus".to_string()),
        windows: vec![lios_connector_sdk::UsageWindow {
            label: "5-hour".to_string(),
            used_percent: Some(12.0),
            remaining_percent: Some(88.0),
            ..Default::default()
        }],
        ..Default::default()
    };
    let good_at = ts("2026-12-26T10:00:00Z");
    store
        .record("codex", good_at, "ok", None, Some(&old_values))
        .unwrap();
    store
        .record(
            "codex",
            ts("2026-12-26T10:10:00Z"),
            "not_connected",
            Some("Codex login was rejected; connect Codex again"),
            None,
        )
        .unwrap();

    // Still inside the 30 minute stale limit: not connected, but the last good values remain.
    let fresh = build_latest(&state(store.clone()), ts("2026-12-26T10:15:00Z")).unwrap();
    let codex = fresh["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "not_connected");
    assert_eq!(codex["fetched_at"], good_at.to_rfc3339());
    assert_eq!(
        codex["last_attempt_at"],
        ts("2026-12-26T10:10:00Z").to_rfc3339()
    );
    assert_eq!(codex["values"]["plan"], "Plus");
    assert_eq!(codex["values"]["windows"][0]["remaining_percent"], 88.0);
    assert_eq!(
        codex["error"],
        "Codex login was rejected; connect Codex again"
    );

    // Past the stale limit the old values are reported stale, never as fresh values or 0%.
    let old = build_latest(&state(store), ts("2026-12-26T11:00:00Z")).unwrap();
    let codex = old["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "stale");
    assert_eq!(codex["values"]["windows"][0]["used_percent"], 12.0);
    assert_eq!(codex["values"]["windows"][0]["remaining_percent"], 88.0);
}

#[tokio::test]
async fn codex_connect_flow_is_authenticated_and_never_exposes_tokens() {
    let dir = std::env::temp_dir().join(format!(
        "lios-codex-connect-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = dir.join("codex-auth.json");
    let auth_store = CodexAuthStore::new(&token_path);

    let polls = Arc::new(AtomicUsize::new(0));
    let polls_handler = polls.clone();
    let upstream = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["client_id"], CODEX_CLIENT_ID);
                Json(json!({
                    "device_auth_id": "device-1",
                    "user_code": "WXYZ-9876",
                    "interval": "3",
                    "expires_in": 900
                }))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(move |Json(body): Json<Value>| {
                let polls = polls_handler.clone();
                async move {
                    assert_eq!(body["device_auth_id"], "device-1");
                    assert_eq!(body["user_code"], "WXYZ-9876");
                    if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                        (
                            StatusCode::FORBIDDEN,
                            Json(json!({"error": "authorization_pending"})),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "authorization_code": "auth-code-1",
                                "code_verifier": "verifier-1"
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/oauth/token",
            post(|body: String| async move {
                assert!(body.contains("grant_type=authorization_code"));
                assert!(body.contains("code=auth-code-1"));
                assert!(body.contains("code_verifier=verifier-1"));
                Json(json!({
                    "access_token": "fixture-access-value",
                    "refresh_token": "fixture-refresh-value"
                }))
            }),
        )
        .route(
            "/backend-api/wham/usage",
            get(|| async { Json(fixture("codex_usage.json")) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, upstream).await;
    });
    let base = format!("http://{addr}");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let manager = Arc::new(CodexConnectManager::new(
        auth_store.clone(),
        endpoints.clone(),
    ));
    let connector = Arc::new(CodexConnector::with_endpoints(auth_store, None, endpoints));
    let store = Arc::new(Store::open_in_memory().unwrap());
    let state = AppState::new(
        store.clone(),
        TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
    .with_codex_connect(manager, reqwest::Client::new())
    .with_codex_connector(connector);
    let app = router(state);

    // Both endpoints require the bearer token.
    let start_no_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/codex/connect")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_no_auth.status(), StatusCode::UNAUTHORIZED);

    let poll_unknown_no_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/codex/connect/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(poll_unknown_no_auth.status(), StatusCode::UNAUTHORIZED);

    let start = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/codex/connect")
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::OK);
    let start_bytes = start.into_body().collect().await.unwrap().to_bytes();
    let start_text = String::from_utf8_lossy(&start_bytes).to_string();
    assert!(!start_text.contains("fixture-access-value"));
    assert!(!start_text.contains("fixture-refresh-value"));
    let start_body: Value = serde_json::from_slice(&start_bytes).unwrap();
    assert_eq!(
        start_body["verification_url"],
        format!("{base}/codex/device")
    );
    assert_eq!(start_body["user_code"], "WXYZ-9876");
    assert_eq!(start_body["interval_seconds"], 3);
    assert_eq!(start_body["expires_in_seconds"], 900);
    let flow_id = start_body["flow_id"].as_str().unwrap().to_string();

    let pending = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/codex/connect/{flow_id}"))
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let pending_bytes = pending.into_body().collect().await.unwrap().to_bytes();
    let pending_body: Value = serde_json::from_slice(&pending_bytes).unwrap();
    assert_eq!(pending_body["status"], "pending");
    assert_eq!(pending_body["user_code"], "WXYZ-9876");
    assert!(!String::from_utf8_lossy(&pending_bytes).contains("fixture-"));

    let connected = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/codex/connect/{flow_id}"))
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let connected_bytes = connected.into_body().collect().await.unwrap().to_bytes();
    let connected_text = String::from_utf8_lossy(&connected_bytes).to_string();
    assert_eq!(connected_text, r#"{"status":"connected"}"#);
    assert!(!connected_text.contains("fixture-"));

    // The snapshot is stored before the status call returns "connected".
    let immediate = store
        .latest_attempt("codex")
        .unwrap()
        .expect("snapshot stored during connect");
    assert_eq!(immediate.outcome, "ok");
    let values = immediate.values.expect("usage values stored");
    assert_eq!(values.plan.as_deref(), Some("Plus"));
    assert_eq!(values.windows.len(), 2);

    let file = std::fs::read_to_string(&token_path).unwrap();
    assert!(file.contains("fixture-access-value"));
    assert!(file.contains("fixture-refresh-value"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // The completed flow is unknown afterwards, and unknown ids are 404.
    let again = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/codex/connect/{flow_id}"))
                .header("Authorization", format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn litellm_daily_history_recorded_without_codex_login() {
    let base = spawn_codex_mock(500).await;
    let dir = unique_dir("litellm-no-login");
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let litellm = LiteLlmCodexConnector::new(Some(base.clone()), Some("litellm-key".into()));
    let connector = CodexConnector::with_endpoints(
        CodexAuthStore::new(dir.join("codex-auth.json")),
        Some(litellm),
        endpoints,
    );
    assert!(!connector.connection().is_ready());
    let connectors: Vec<Arc<dyn Connector>> = vec![Arc::new(connector)];
    let store = Arc::new(Store::open_in_memory().unwrap());
    let at = ts("2026-12-26T12:00:00Z");

    scheduler::run_cycle(&store, &connectors, &reqwest::Client::new(), at).await;

    let latest = store.latest_attempt("codex").unwrap().unwrap();
    assert_eq!(latest.outcome, "not_connected");
    assert_eq!(latest.error.as_deref(), Some("Codex is not connected"));
    let values = latest.values.as_ref().expect("daily history recorded");
    assert!(values.plan.is_none());
    assert!(values.windows.is_empty());
    assert_eq!(values.daily.len(), 4);
    assert_eq!(
        values
            .daily
            .iter()
            .find(|d| d.date == "2026-12-25")
            .unwrap()
            .requests,
        5
    );
    assert_eq!(
        store
            .daily_sum("codex", "2026-12-25", "2026-12-25")
            .unwrap(),
        (5, 400)
    );

    let body = build_latest(&state(store.clone()), at).unwrap();
    let codex = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "not_connected");
    assert!(codex["values"].is_null(), "no percentages without login");
    assert_eq!(codex["derived"]["daily"].as_array().unwrap().len(), 4);
    assert_eq!(codex["derived"]["today"]["requests"], 3);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn litellm_daily_history_survives_rejected_codex_login() {
    let base = spawn_codex_mock(401).await;
    let dir = unique_dir("litellm-rejected");
    let path = dir.join("codex-auth.json");
    let auth = CodexAuthStore::new(&path);
    auth.save_tokens(&CodexTokens::new("rejected-access", "spent-refresh"))
        .await
        .unwrap();
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let litellm = LiteLlmCodexConnector::new(Some(base.clone()), Some("litellm-key".into()));
    let connector = CodexConnector::with_endpoints(auth, Some(litellm), endpoints);
    assert!(connector.connection().is_ready());
    let connectors: Vec<Arc<dyn Connector>> = vec![Arc::new(connector)];
    let store = Arc::new(Store::open_in_memory().unwrap());
    let at = ts("2026-12-26T12:00:00Z");

    scheduler::run_cycle(&store, &connectors, &reqwest::Client::new(), at).await;

    assert!(!path.exists(), "rejected login clears stored tokens");
    let latest = store.latest_attempt("codex").unwrap().unwrap();
    assert_eq!(latest.outcome, "not_connected");
    assert!(latest
        .error
        .as_deref()
        .unwrap()
        .contains("Codex login was rejected"));
    let values = latest.values.as_ref().expect("daily history recorded");
    assert!(values.plan.is_none());
    assert!(values.windows.is_empty());
    assert_eq!(values.daily.len(), 4);

    let body = build_latest(&state(store), at).unwrap();
    let codex = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "not_connected");
    assert!(codex["values"].is_null(), "no percentages after rejection");
    assert_eq!(codex["derived"]["daily"].as_array().unwrap().len(), 4);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn litellm_daily_history_survives_usage_endpoint_failure() {
    let base = spawn_codex_mock(500).await;
    let dir = unique_dir("litellm-usage-failure");
    let auth = CodexAuthStore::new(dir.join("codex-auth.json"));
    auth.save_tokens(&CodexTokens::new("opaque-access", "refresh"))
        .await
        .unwrap();
    let endpoints = CodexEndpoints {
        issuer: base.clone(),
        usage_url: format!("{base}/backend-api/wham/usage"),
        client_id: CODEX_CLIENT_ID.to_string(),
    };
    let litellm = LiteLlmCodexConnector::new(Some(base.clone()), Some("litellm-key".into()));
    let connector = CodexConnector::with_endpoints(auth, Some(litellm), endpoints);
    let connectors: Vec<Arc<dyn Connector>> = vec![Arc::new(connector)];
    let store = Arc::new(Store::open_in_memory().unwrap());
    // An earlier reading survives when a later usage fetch fails.
    store
        .record(
            "codex",
            ts("2026-12-26T10:00:00Z"),
            "ok",
            None,
            Some(&codex_values(&[("2026-12-15", 7, 700)])),
        )
        .unwrap();
    let at = ts("2026-12-26T12:00:00Z");

    scheduler::run_cycle(&store, &connectors, &reqwest::Client::new(), at).await;

    let latest = store.latest_attempt("codex").unwrap().unwrap();
    assert_eq!(latest.outcome, "failed");
    assert!(latest.error.as_deref().unwrap().contains("HTTP 500"));
    let values = latest.values.as_ref().expect("daily history recorded");
    assert!(values.plan.is_none());
    assert!(values.windows.is_empty());
    assert_eq!(values.daily.len(), 4);

    let body = build_latest(&state(store), ts("2026-12-26T12:01:00Z")).unwrap();
    let codex = body["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["provider"] == "codex")
        .unwrap();
    assert_eq!(codex["status"], "failed");
    let daily = codex["derived"]["daily"].as_array().unwrap();
    assert_eq!(daily.len(), 5, "old and new daily history both kept");
    assert!(daily.iter().any(|d| d["date"] == "2026-12-15"));
    assert_eq!(codex["derived"]["today"]["requests"], 3);
    let _ = std::fs::remove_dir_all(dir);
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let body = match body {
        Some(v) => {
            builder = builder.header("Content-Type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn health_upload_requires_auth_and_is_idempotent() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store.clone()));
    let payload = json!({
        "measurements": [
            {
                "id": "sample-1",
                "metric": "weight",
                "value": 70.0,
                "unit": "kg",
                "measured_at": "2026-12-27T08:00:00Z"
            },
            {
                "id": "sample-2",
                "metric": "weight",
                "value": 70.5,
                "unit": "kg",
                "measured_at": "2026-12-26T08:00:00Z"
            }
        ]
    });

    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        None,
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 2);
    assert!(body["last_uploaded_at"].is_string());

    // Re-uploading the same HealthKit sample ids does not duplicate rows.
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 2);
    assert_eq!(
        store
            .health_measurements(health::HEALTH_KIND, health::WEIGHT_METRIC)
            .unwrap()
            .len(),
        2
    );

    let (status, body) = send_json(&app, "GET", "/v1/health/latest", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["metric"], "weight");
    assert_eq!(body["unit"], "kg");
    assert_eq!(body["latest"]["value"], 70.0);
    assert_eq!(body["latest"]["measured_at"], "2026-12-27T08:00:00+00:00");
}

#[tokio::test]
async fn health_upload_validates_kind_payload_and_limits() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store));
    let valid = json!({
        "measurements": [{
            "id": "s1",
            "metric": "weight",
            "value": 80.0,
            "unit": "kg",
            "measured_at": "2026-12-27T08:00:00Z"
        }]
    });

    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/uploads/steps",
        Some(TOKEN),
        Some(valid.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut bad = valid.clone();
    bad["measurements"][0]["unit"] = json!("lb");
    let (status, error) =
        send_json(&app, "POST", "/v1/uploads/health", Some(TOKEN), Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"].as_str().unwrap().contains("expected kg"));

    let mut bad = valid.clone();
    bad["measurements"][0]["metric"] = json!("heart_rate");
    let (status, error) =
        send_json(&app, "POST", "/v1/uploads/health", Some(TOKEN), Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("unsupported metric"));

    let mut bad = valid.clone();
    bad["measurements"][0]["value"] = json!(-5);
    let (status, _) = send_json(&app, "POST", "/v1/uploads/health", Some(TOKEN), Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut empty_id = valid.clone();
    empty_id["measurements"][0]["id"] = json!("  ");
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(empty_id),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut many = Vec::with_capacity(5001);
    for i in 0..5001 {
        many.push(json!({
            "id": format!("batch-{i}"),
            "metric": "weight",
            "value": 70.0,
            "unit": "kg",
            "measured_at": "2026-12-27T08:00:00Z"
        }));
    }
    let (status, error) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(json!({ "measurements": many })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("too many measurements"));

    let mut bad_delete = valid.clone();
    bad_delete["deleted_ids"] = json!(["  "]);
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(bad_delete),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let many_deleted: Vec<String> = (0..5001).map(|i| format!("deleted-{i}")).collect();
    let (status, error) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(json!({ "measurements": [], "deleted_ids": many_deleted })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error["error"]
        .as_str()
        .unwrap()
        .contains("too many deleted ids"));
}

#[tokio::test]
async fn health_upload_removes_deleted_samples_idempotently() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store.clone()));
    let payload = json!({
        "measurements": [
            {
                "id": "kept-sample",
                "metric": "weight",
                "value": 70.0,
                "unit": "kg",
                "measured_at": "2026-12-26T08:00:00Z"
            },
            {
                "id": "removed-sample",
                "metric": "weight",
                "value": 71.0,
                "unit": "kg",
                "measured_at": "2026-12-27T08:00:00Z"
            }
        ]
    });
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let first_upload = store
        .last_upload(health::HEALTH_KIND)
        .unwrap()
        .expect("upload recorded");
    let delete_only = json!({
        "measurements": [],
        "deleted_ids": ["removed-sample"]
    });
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(delete_only.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 0);
    assert_eq!(body["deleted"], 1);
    assert!(store.last_upload(health::HEALTH_KIND).unwrap().unwrap() >= first_upload);

    let remaining = store
        .health_measurements(health::HEALTH_KIND, health::WEIGHT_METRIC)
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].client_id, "kept-sample");

    // Re-sending the deletion is a no-op.
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/uploads/health",
        Some(TOKEN),
        Some(delete_only),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], 0);
    assert_eq!(
        store
            .health_measurements(health::HEALTH_KIND, health::WEIGHT_METRIC)
            .unwrap()
            .len(),
        1
    );

    // Mixed batch: archive one sample and remove the other in one accepted request.
    let mixed = json!({
        "measurements": [{
            "id": "kept-sample",
            "metric": "weight",
            "value": 69.5,
            "unit": "kg",
            "measured_at": "2026-12-26T08:00:00Z"
        }],
        "deleted_ids": ["kept-sample"]
    });
    let (status, body) =
        send_json(&app, "POST", "/v1/uploads/health", Some(TOKEN), Some(mixed)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["deleted"], 1);
    assert!(store
        .health_measurements(health::HEALTH_KIND, health::WEIGHT_METRIC)
        .unwrap()
        .is_empty());

    let (status, body) = send_json(&app, "GET", "/v1/health/latest", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "pending");
    assert!(body["latest"].is_null());
}

#[test]
fn health_latest_computes_changes_trend_and_staleness() {
    let store = Store::open_in_memory().unwrap();
    let now = ts("2026-12-27T12:00:00Z");
    let values = [
        ("a", "2026-10-01T08:00:00Z", 76.0),
        ("b", "2026-11-20T08:00:00Z", 74.0),
        ("c", "2026-12-18T08:00:00Z", 73.0),
        ("d", "2026-12-26T08:00:00Z", 72.5),
        ("e", "2026-12-27T08:00:00Z", 72.0),
    ];
    let items: Vec<NewHealthMeasurement> = values
        .iter()
        .map(|(id, at, value)| NewHealthMeasurement {
            client_id: id.to_string(),
            metric: "weight".to_string(),
            value: *value,
            unit: "kg".to_string(),
            measured_at: ts(at),
        })
        .collect();
    store
        .upsert_health_measurements(health::HEALTH_KIND, &items)
        .unwrap();
    store.touch_upload(health::HEALTH_KIND, now).unwrap();

    let body = health::build_latest(&store, now, Duration::from_secs(1800), Tz::UTC).unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["latest"]["value"], 72.0);
    assert_eq!(body["changes"]["today"]["delta"], -0.5);
    assert_eq!(body["changes"]["today"]["from"]["value"], 72.5);
    assert_eq!(body["changes"]["7_days"]["delta"], -1.0);
    assert_eq!(body["changes"]["7_days"]["from"]["value"], 73.0);
    assert_eq!(body["changes"]["30_days"]["delta"], -2.0);
    assert_eq!(body["changes"]["30_days"]["from"]["value"], 74.0);
    assert_eq!(body["changes"]["longer"]["delta"], -4.0);
    assert_eq!(body["changes"]["longer"]["from"]["value"], 76.0);
    let trend = body["trend"].as_array().unwrap();
    assert_eq!(trend.len(), 3);
    assert_eq!(trend[0]["date"], "2026-12-18");
    assert_eq!(trend[2]["date"], "2026-12-27");
    assert_eq!(trend[2]["value"], 72.0);

    let stale = health::build_latest(
        &store,
        now + chrono::Duration::seconds(1801),
        Duration::from_secs(1800),
        Tz::UTC,
    )
    .unwrap();
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["latest"]["value"], 72.0);

    let empty = Store::open_in_memory().unwrap();
    let pending = health::build_latest(&empty, now, Duration::from_secs(1800), Tz::UTC).unwrap();
    assert_eq!(pending["status"], "pending");
    assert!(pending["latest"].is_null());
    assert!(pending["changes"].is_null());
    assert_eq!(pending["trend"].as_array().unwrap().len(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_connect_flow_passes_the_code_to_claude_code() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "lios-claude-connect-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    // Stands in for Claude Code: same commands and output shape.
    let bin = dir.join("claude");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
case "$1 $2" in
"auth login")
  echo "If the browser didn't open, visit:"
  echo "https://claude.ai/oauth/authorize?state=fixture"
  printf 'Paste code here if prompted > '
  read -r code
  [ "$code" = "good#code" ] || exit 1
  touch "$CLAUDE_CONFIG_DIR/logged-in" ;;
"auth status")
  [ -f "$CLAUDE_CONFIG_DIR/logged-in" ] && echo '{"loggedIn":true}' || echo '{"loggedIn":false}' ;;
"-p /usage")
  echo '{"is_error":false,"result":"Current session: 2% used · resets Dec 27 at 8:20pm (UTC)"}' ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cli = ClaudeCli::new(&bin, dir.join("config"));
    let connector = Arc::new(ClaudeConnector::new(cli.clone()));
    let store = Arc::new(Store::open_in_memory().unwrap());
    scheduler::run_connector(
        &store,
        connector.as_ref(),
        &reqwest::Client::new(),
        Utc::now(),
    )
    .await;
    assert_eq!(
        store.latest_attempt("claude").unwrap().unwrap().outcome,
        "not_connected"
    );
    let app = router(
        state(store.clone()).with_claude(Arc::new(ClaudeConnectManager::new(cli)), connector),
    );

    let send = |uri: String, body: Value, token: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("Authorization", format!("Bearer {token}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            (status, body)
        }
    };
    let start = || send("/v1/claude/connect".into(), json!({}), TOKEN);
    let code_uri = |flow: &Value| format!("/v1/claude/connect/{}/code", flow.as_str().unwrap());

    let (status, _) = send("/v1/claude/connect".into(), json!({}), "wrong").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = start().await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["verification_url"],
        "https://claude.ai/oauth/authorize?state=fixture"
    );
    let uri = code_uri(&body["flow_id"]);
    let (status, _) = send(uri.clone(), json!({"code": "a\nb"}), TOKEN).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, body) = send(uri.clone(), json!({"code": "bad"}), TOKEN).await;
    assert_eq!(body["status"], "failed");
    // A used flow is gone.
    let (status, _) = send(uri, json!({"code": "good#code"}), TOKEN).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, body) = start().await;
    let (_, body) = send(
        code_uri(&body["flow_id"]),
        json!({"code": " good#code "}),
        TOKEN,
    )
    .await;
    assert_eq!(body["status"], "connected");
    let attempt = store.latest_attempt("claude").unwrap().unwrap();
    assert_eq!(attempt.outcome, "ok");
    assert_eq!(attempt.values.unwrap().windows[0].used_percent, Some(2.0));

    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn latest_compares_claude_and_codex() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let now = Utc::now();
    let week = |label: &str, used: f64| ProviderValues {
        windows: vec![UsageWindow {
            label: label.to_string(),
            used_percent: Some(used),
            resets_at: Some(now + chrono::Duration::days(4)),
            ..Default::default()
        }],
        ..Default::default()
    };
    for (provider, label, earlier, used) in [
        ("claude", "Current week", 30.0, 61.0),
        ("codex", "Weekly", 10.0, 28.0),
    ] {
        for (at, value) in [(now - chrono::Duration::days(1), earlier), (now, used)] {
            store
                .record(provider, at, "ok", None, Some(&week(label, value)))
                .unwrap();
        }
    }

    let body = build_latest(&state(store.clone()), now).unwrap();
    let overview = &body["overview"];
    assert_eq!(overview["recommendation"]["advice"], "use");
    assert_eq!(overview["recommendation"]["provider"], "codex");
    assert_eq!(overview["recommendation"]["window"], "week");
    let claude = &overview["providers"][0];
    assert_eq!(claude["week"]["outlook"], "will_hit");
    assert_eq!(claude["history"].as_array().unwrap().len(), 2);
    assert_eq!(claude["history"][0][1], 30.0);

    store
        .record("codex", now, "not_connected", Some("gone"), None)
        .unwrap();
    let body = build_latest(&state(store), now).unwrap();
    let providers = body["overview"]["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(body["overview"]["recommendation"]["advice"], "running_out");
}

#[tokio::test]
async fn health_takes_steps_and_sleep_and_replaces_a_window() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = router(state(store.clone()));
    // 23:00 UTC is always at night in Europe/Vienna, and two days ago is recent.
    let start = (Utc::now().date_naive() - chrono::Duration::days(2))
        .and_hms_opt(23, 0, 0)
        .unwrap()
        .and_utc();
    let item = |id: &str, metric: &str, value: f64, unit: &str| {
        json!({ "id": id, "metric": metric, "value": value, "unit": unit,
                "measured_at": start.to_rfc3339() })
    };
    let upload = |body: Value| {
        let app = app.clone();
        async move { send_json(&app, "POST", "/v1/uploads/health", Some(TOKEN), Some(body)).await }
    };
    let (status, _) = upload(json!({ "measurements": [
        item("a", "steps", 500.0, "count"),
        item("b", "sleep_deep", 60.0, "min"),
        item("w", "weight", 80.0, "kg"),
    ]}))
    .await;
    assert_eq!(status, StatusCode::OK);

    // Apple Health rewrote the sleep sample: the old one must go, weight must stay.
    let from = (start - chrono::Duration::days(1)).to_rfc3339();
    let (status, _) = upload(json!({
        "measurements": [item("c", "sleep_rem", 30.0, "min")],
        "replace": { "metrics": ["sleep_deep", "sleep_rem"], "from": from },
    }))
    .await;
    assert_eq!(status, StatusCode::OK);
    let count = |metric| {
        store
            .health_measurements(health::HEALTH_KIND, metric)
            .unwrap()
            .len()
    };
    assert_eq!(
        (
            count("sleep_deep"),
            count("sleep_rem"),
            count("steps"),
            count("weight")
        ),
        (0, 1, 1, 1)
    );

    let (status, _) = upload(json!({ "replace": { "metrics": ["weight"], "from": from } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = upload(json!({ "measurements": [item("d", "steps", 5.0, "kg")] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, body) = send_json(
        &app,
        "GET",
        "/v1/health/latest?tz=Europe/Vienna",
        Some(TOKEN),
        None,
    )
    .await;
    assert!(body["steps"].is_object());
    assert!(body["headline"].is_string());
    // Half an hour of sleep is too short to score.
    let night = &body["sleep"]["nights"][0];
    assert_eq!(night["asleep_minutes"], 30);
    assert!(night.as_object().unwrap().contains_key("score"));
    assert!(night["score"].is_null());
}

#[test]
fn health_latest_scores_every_night_and_last_night() {
    let store = Store::open_in_memory().unwrap();
    let now: chrono::DateTime<Utc> = "2026-03-20T12:00:00Z".parse().unwrap();
    let night = |id: &str, start: &str, minutes: f64| NewHealthMeasurement {
        client_id: id.to_string(),
        metric: "sleep_asleep".to_string(),
        value: minutes,
        unit: "min".to_string(),
        measured_at: start.parse().unwrap(),
    };
    store
        .upsert_health_measurements(
            health::HEALTH_KIND,
            &[
                night("a", "2026-03-18T23:00:00Z", 480.0),
                night("b", "2026-03-19T23:00:00Z", 330.0),
            ],
        )
        .unwrap();
    let body = health::build_latest(&store, now, Duration::from_secs(1800), Tz::UTC).unwrap();
    assert_eq!(body["sleep"]["nights"][0]["score"], 100);
    assert_eq!(body["sleep"]["nights"][1]["score"], 63);
    assert_eq!(body["sleep"]["last_night"]["score"], 63);
}
