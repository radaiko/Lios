use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connector_sdk::{Money, ProviderValues};
use lios_server::api::{build_latest, router, AppState};
use lios_server::store::Store;
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";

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
