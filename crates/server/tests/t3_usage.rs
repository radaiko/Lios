use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_server::api::{router, AppState};
use lios_server::store::Store;
use lios_server::t3_usage::{build_usage, T3Bucket};
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_TOKEN: &str = "test-app-token-0123456789abcdef";
const UPLOAD_TOKEN: &str = "test-upload-token-0123456789abcd";

fn state(store: Arc<Store>) -> AppState {
    AppState::new(
        store,
        APP_TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
}

fn upload_app(store: Arc<Store>) -> Router {
    router(state(store).with_t3_upload_token(Some(UPLOAD_TOKEN.to_string())))
}

fn ts(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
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

fn bucket(day: &str, provider: &str, model: &str, tokens: i64, cost: f64) -> Value {
    json!({
        "day": day,
        "provider": provider,
        "model": model,
        "uncached_input_tokens": tokens,
        "cached_input_tokens": 0,
        "cache_creation_tokens": 0,
        "output_tokens": 0,
        "reasoning_tokens": 0,
        "cost_usd": cost,
        "unpriced_tokens": 0,
    })
}

fn upload_body(machine: &str, since: &str, until: &str, buckets: Vec<Value>) -> Value {
    json!({
        "machine": machine,
        "since_day": since,
        "until_day": until,
        "buckets": buckets,
    })
}

fn stored_bucket(day: &str, provider: &str, model: &str, tokens: u64, cost: f64) -> T3Bucket {
    T3Bucket {
        day: day.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        uncached_input_tokens: tokens,
        cached_input_tokens: 0,
        cache_creation_tokens: 0,
        output_tokens: 0,
        reasoning_tokens: 0,
        cost_usd: cost,
        unpriced_tokens: 0,
        estimated_cost_usd: None,
        litellm_spend_usd: None,
    }
}

#[tokio::test]
async fn t3_usage_auth_is_separate_and_absent_token_means_404() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let disabled = router(state(store.clone()));
    let payload = upload_body(
        "laptop",
        "2030-01-01",
        "2030-01-02",
        vec![bucket("2030-01-02", "claude", "claude-x", 10, 0.5)],
    );
    let (status, _) = send_json(
        &disabled,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_json(&disabled, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let app = upload_app(store);
    let (status, _) = send_json(&app, "POST", "/v1/t3-usage", None, Some(payload.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(APP_TOKEN),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send_json(&app, "GET", "/v1/t3-usage", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send_json(&app, "GET", "/v1/t3-usage", Some(UPLOAD_TOKEN), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send_json(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);

    // The upload token is not an app token on any other route either.
    let (status, _) = send_json(&app, "GET", "/v1/ai-usage/latest", Some(UPLOAD_TOKEN), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upload_replaces_machine_range_without_double_counting() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = upload_app(store);
    let today = Utc::now().date_naive();
    let today_text = today.format("%Y-%m-%d").to_string();
    let older_text = (today - chrono::Duration::days(2))
        .format("%Y-%m-%d")
        .to_string();
    let older2_text = (today - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();

    let older = upload_body(
        "laptop",
        &older_text,
        &older2_text,
        vec![bucket(&older2_text, "claude", "claude-x", 7, 0.1)],
    );
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(older),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let first = upload_body(
        "laptop",
        &today_text,
        &today_text,
        vec![bucket(&today_text, "claude", "claude-x", 100, 1.0)],
    );
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(first.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);

    // Re-sending the same range replaces it; it does not add up.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(first),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send_json(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(body["periods"]["today"]["tokens"], 100);
    assert_eq!(body["periods"]["today"]["cost_usd"], 1.0);
    assert_eq!(body["periods"]["7_days"]["tokens"], 107);

    let replacement = upload_body(
        "laptop",
        &today_text,
        &today_text,
        vec![bucket(&today_text, "claude", "claude-x", 40, 0.5)],
    );
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(replacement),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send_json(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(body["periods"]["today"]["tokens"], 40);
    assert_eq!(body["periods"]["today"]["cost_usd"], 0.5);
    // The earlier day outside the replaced range is still there.
    assert_eq!(body["periods"]["7_days"]["tokens"], 47);
    assert_eq!(body["periods"]["30_days"]["tokens"], 47);
}

#[tokio::test]
async fn two_machines_are_summed_and_replacing_one_leaves_the_other() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = upload_app(store);
    let today = Utc::now().date_naive().format("%Y-%m-%d").to_string();

    let mut one = bucket(&today, "claude", "claude-a", 100, 1.0);
    one["output_tokens"] = json!(10);
    let mut two = bucket(&today, "codex", "gpt-b", 50, 0.25);
    two["output_tokens"] = json!(5);
    two["reasoning_tokens"] = json!(3); // already part of output, not a total

    for (machine, item) in [("beta", one), ("alpha", two)] {
        let body = upload_body(machine, &today, &today, vec![item]);
        let (status, _) =
            send_json(&app, "POST", "/v1/t3-usage", Some(UPLOAD_TOKEN), Some(body)).await;
        assert_eq!(status, StatusCode::OK);
    }

    let (_, body) = send_json(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    let today_usage = &body["periods"]["today"];
    assert_eq!(today_usage["tokens"], 165);
    assert_eq!(today_usage["output_tokens"], 15);
    assert_eq!(today_usage["cost_usd"], 1.25);
    let models = today_usage["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    // Sorted by cost descending.
    assert_eq!(models[0]["provider"], "claude");
    assert_eq!(models[0]["model"], "claude-a");
    assert_eq!(models[0]["tokens"], 110);
    assert_eq!(models[0]["cost_usd"], 1.0);
    assert_eq!(models[1]["provider"], "codex");
    assert_eq!(models[1]["model"], "gpt-b");
    assert_eq!(models[1]["tokens"], 55);
    assert_eq!(models[1]["cost_usd"], 0.25);
    let machines = body["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 2);
    assert_eq!(machines[0]["name"], "alpha");
    assert_eq!(machines[1]["name"], "beta");

    let replacement = upload_body(
        "beta",
        &today,
        &today,
        vec![bucket(&today, "claude", "claude-a", 10, 0.1)],
    );
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(replacement),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = send_json(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(body["periods"]["today"]["tokens"], 65);
    assert_eq!(body["periods"]["today"]["cost_usd"], 0.35);
}

#[test]
fn periods_use_utc_day_boundaries_and_mark_incomplete_cost() {
    let store = Store::open_in_memory().unwrap();
    let now = ts("2030-01-10T12:00:00Z");
    let buckets = vec![
        stored_bucket("2030-01-10", "claude", "claude-x", 1, 0.01),
        stored_bucket("2030-01-04", "claude", "claude-x", 10, 0.10),
        stored_bucket("2030-01-03", "codex", "gpt-x", 100, 0.20),
        stored_bucket("2029-12-12", "claude", "claude-x", 1000, 1.00),
        stored_bucket("2029-12-11", "claude", "claude-x", 10_000, 10.0),
    ];
    store
        .replace_t3_usage("laptop", "2029-12-11", "2030-01-10", &buckets, now)
        .unwrap();
    // A fresh machine, and one whose upload is older than one hour.
    let fresh = vec![stored_bucket("2030-01-10", "codex", "gpt-x", 1, 0.01)];
    store
        .replace_t3_usage(
            "fresh",
            "2030-01-10",
            "2030-01-10",
            &fresh,
            ts("2030-01-10T11:59:00Z"),
        )
        .unwrap();
    store
        .replace_t3_usage(
            "old",
            "2030-01-10",
            "2030-01-10",
            &[],
            ts("2030-01-10T10:58:59Z"),
        )
        .unwrap();
    // The laptop itself is fresh at `now` from its replace call.
    let body = build_usage(&store, now).unwrap();
    assert_eq!(body["periods"]["today"]["tokens"], 2);
    assert_eq!(body["periods"]["7_days"]["tokens"], 12);
    assert_eq!(body["periods"]["30_days"]["tokens"], 1112);
    assert_eq!(body["periods"]["today"]["cost_usd"], 0.02);
    assert_eq!(body["periods"]["30_days"]["cost_usd"], 1.32);
    assert_eq!(body["periods"]["30_days"]["cost_incomplete"], false);
    let machines = body["machines"].as_array().unwrap();
    assert_eq!(machines.len(), 3);
    let stale = |name: &str| {
        machines.iter().find(|m| m["name"] == name).unwrap()["stale"]
            .as_bool()
            .unwrap()
    };
    assert!(!stale("laptop"));
    assert!(!stale("fresh"));
    assert!(stale("old"));
}

#[test]
fn machine_without_uploads_has_empty_machines_and_incomplete_marks_only_its_period() {
    let store = Store::open_in_memory().unwrap();
    let now = ts("2030-01-10T12:00:00Z");
    let empty = build_usage(&store, now).unwrap();
    assert!(empty["machines"].as_array().unwrap().is_empty());
    assert_eq!(empty["periods"]["today"]["tokens"], 0);

    let mut unpriced = stored_bucket("2030-01-03", "claude", "claude-x", 5, 0.0);
    unpriced.unpriced_tokens = 7;
    store
        .replace_t3_usage("laptop", "2030-01-03", "2030-01-03", &[unpriced], now)
        .unwrap();
    let body = build_usage(&store, now).unwrap();
    assert_eq!(body["periods"]["today"]["cost_incomplete"], false);
    assert_eq!(body["periods"]["7_days"]["cost_incomplete"], false);
    assert_eq!(body["periods"]["30_days"]["cost_incomplete"], true);
    assert_eq!(body["periods"]["30_days"]["unpriced_tokens"], 7);
}

#[tokio::test]
async fn upload_accepts_max_buckets_with_max_length_names() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = upload_app(store);
    let day = "2030-01-02";
    let long_name = "m".repeat(200);
    let buckets: Vec<Value> = (0..5000)
        .map(|i| {
            bucket(
                day,
                &long_name,
                &format!("{}{i:04}", "m".repeat(196)),
                1,
                0.0,
            )
        })
        .collect();
    let payload = upload_body("laptop", day, day, buckets);
    let text = payload.to_string();
    assert!(
        text.len() > 2 * 1024 * 1024,
        "fixture must exceed axum's default 2 MiB limit, got {} bytes",
        text.len()
    );
    let (status, body) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(UPLOAD_TOKEN),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["accepted"], 5000);

    // Unauthorized requests are rejected before the large body is processed.
    let (status, _) = send_json(
        &app,
        "POST",
        "/v1/t3-usage",
        Some(APP_TOKEN),
        Some(json!({ "pad": "x".repeat(100) })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upload_validation_rejects_bad_bodies() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = upload_app(store);
    let good = upload_body(
        "laptop",
        "2030-01-01",
        "2030-01-10",
        vec![bucket("2030-01-02", "claude", "claude-x", 10, 0.5)],
    );

    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut bad = good.clone();
    bad["machine"] = json!("  ");
    cases.push(("empty machine", bad));

    let mut bad = good.clone();
    bad["machine"] = json!("lap\ntop");
    cases.push(("control machine", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["provider"] = json!("claude\u{0007}");
    cases.push(("control provider", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["model"] = json!("m".repeat(201));
    cases.push(("long model", bad));

    let mut bad = good.clone();
    bad["since_day"] = json!("2030-1-1");
    cases.push(("bad since", bad));

    let mut bad = good.clone();
    bad["until_day"] = json!("2030-02-30");
    cases.push(("bad until", bad));

    let mut bad = good.clone();
    bad["since_day"] = json!("2030-01-09");
    bad["until_day"] = json!("2030-01-01");
    cases.push(("reversed range", bad));

    let mut bad = good.clone();
    bad["since_day"] = json!("2030-01-01");
    bad["until_day"] = json!("2031-03-01");
    cases.push(("range too long", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["day"] = json!("2030-01-11");
    cases.push(("bucket outside range", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["uncached_input_tokens"] = json!(-1);
    cases.push(("negative tokens", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["cost_usd"] = json!(-0.5);
    cases.push(("negative cost", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["output_tokens"] = json!(1.5);
    cases.push(("fractional tokens", bad));

    let mut bad = good.clone();
    bad["buckets"][0]["provider"] = json!("");
    cases.push(("empty provider", bad));

    let mut bad = good.clone();
    bad.as_object_mut().unwrap().remove("buckets");
    cases.push(("missing buckets", bad));

    let many: Vec<Value> = (0..5001)
        .map(|_| bucket("2030-01-02", "claude", "claude-x", 1, 0.0))
        .collect();
    cases.push((
        "too many buckets",
        upload_body("laptop", "2030-01-01", "2030-01-10", many),
    ));

    for (name, payload) in cases {
        let (status, body) = send_json(
            &app,
            "POST",
            "/v1/t3-usage",
            Some(UPLOAD_TOKEN),
            Some(payload),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "case {name}: {body}");
        assert!(body["error"].is_string(), "case {name}: {body}");
    }
}
