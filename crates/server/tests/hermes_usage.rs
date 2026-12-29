//! `/v1/hermes-usage`: validation, replacement, aggregation, auth and pricing.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_server::api::{router, AppState};
use lios_server::hermes_usage::{build_usage, MAX_BUCKETS};
use lios_server::litellm_pricing::LiteLlmPricing;
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_TOKEN: &str = "test-app-token-0123456789abcdef";
const UPLOAD_TOKEN: &str = "test-hermes-token-0123456789abcd";
const PRICING_KEY: &str = "sk-test-pricing-key-must-not-be-logged";
const URI: &str = "/v1/hermes-usage";

fn state(store: Arc<Store>) -> AppState {
    AppState::new(
        store,
        APP_TOKEN.to_string(),
        Duration::from_secs(1800),
        Tz::UTC,
    )
}

fn app(store: Arc<Store>, pricing: Option<LiteLlmPricing>) -> Router {
    router(
        state(store)
            .with_hermes_upload_token(Some(UPLOAD_TOKEN.to_string()))
            .with_litellm_pricing(pricing),
    )
}

fn new_app() -> (Router, Arc<Store>) {
    let store = Arc::new(Store::open_in_memory().unwrap());
    (app(store.clone(), None), store)
}

async fn send(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<String>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let request = request
        .body(body.map_or_else(Body::empty, Body::from))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn post(app: &Router, body: &Value) -> (StatusCode, Value) {
    send(app, "POST", URI, Some(UPLOAD_TOKEN), Some(body.to_string())).await
}

/// A date `ago` days before today.
fn day(ago: i64) -> String {
    (Utc::now().date_naive() - chrono::Duration::days(ago)).to_string()
}

/// 100 input tokens Hermes could not price.
fn bucket(day: &str, model: &str) -> Value {
    json!({
        "day": day, "provider": "custom", "model": model,
        "input_tokens": 100, "output_tokens": 0, "cache_read_tokens": 0,
        "cache_write_tokens": 0, "reasoning_tokens": 0,
        "estimated_cost_usd": 0.0, "actual_cost_usd": 0.0,
        "cost_status": "unknown", "cost_source": "none",
    })
}

fn priced(day: &str, model: &str, cost: f64) -> Value {
    let mut bucket = bucket(day, model);
    bucket["estimated_cost_usd"] = json!(cost);
    bucket["cost_status"] = json!("estimated");
    bucket["cost_source"] = json!("official_docs_snapshot");
    bucket
}

fn body(machine: &str, since: &str, until: &str, buckets: Vec<Value>) -> Value {
    json!({ "machine": machine, "since_day": since, "until_day": until, "buckets": buckets })
}

async fn usage(app: &Router) -> Value {
    let (status, usage) = send(app, "GET", URI, Some(APP_TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    usage
}

#[tokio::test]
async fn auth_is_separate_and_a_missing_upload_token_means_404() {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let payload = body("vm", &day(6), &day(0), vec![bucket(&day(0), "m")]).to_string();
    // T3 being on does not turn Hermes on.
    let disabled =
        router(state(store.clone()).with_t3_upload_token(Some(UPLOAD_TOKEN.to_string())));
    for (method, token) in [("POST", UPLOAD_TOKEN), ("GET", APP_TOKEN)] {
        let (status, _) = send(&disabled, method, URI, Some(token), Some(payload.clone())).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }

    let app = app(store, None);
    for token in [None, Some(APP_TOKEN), Some("wrong-token-0123456789")] {
        let (status, _) = send(&app, "POST", URI, token, Some(payload.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
    }
    for token in [None, Some(UPLOAD_TOKEN)] {
        let (status, _) = send(&app, "GET", URI, token, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
    }
    assert_eq!(usage(&app).await["machines"], json!([]));
    // The Hermes token opens nothing of T3.
    let (status, _) = send(&app, "GET", "/v1/t3-usage", Some(APP_TOKEN), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bad_uploads_are_refused_whole() {
    let (app, store) = new_app();
    let good = || body("vm", &day(6), &day(0), vec![bucket(&day(0), "m")]);
    let change = |pointer: &str, value: Value| {
        let mut bad = good();
        *bad.pointer_mut(pointer).unwrap() = value;
        bad
    };
    let mut extra_top = good();
    extra_top["extra"] = json!(1);
    let mut extra_bucket = good();
    extra_bucket["buckets"][0]["billing_base_url"] = json!("http://internal");
    let mut missing = good();
    missing["buckets"][0]
        .as_object_mut()
        .unwrap()
        .remove("cost_source");
    let mut duplicate = good();
    duplicate["buckets"] = json!([bucket(&day(0), "m"), bucket(&day(0), "m")]);
    let cases = [
        extra_top,
        extra_bucket,
        missing,
        duplicate,
        change("/machine", json!(" ")),
        change("/machine", json!("a".repeat(201))),
        change("/since_day", json!("2030-1-1")),
        change("/since_day", json!(day(-1))),
        change("/since_day", json!(day(400))),
        // Just outside the window on both sides.
        change("/buckets/0/day", json!(day(7))),
        change("/buckets/0/day", json!(day(-1))),
        change("/buckets/0/model", json!("")),
        change("/buckets/0/provider", json!("a\nb")),
        change("/buckets/0/input_tokens", json!(-1)),
        change("/buckets/0/input_tokens", json!(1.5)),
        change("/buckets/0/estimated_cost_usd", json!(-0.1)),
        change("/buckets/0/actual_cost_usd", json!("1")),
        change("/buckets/0/cost_status", json!(null)),
        change("/buckets", json!(vec![json!({}); MAX_BUCKETS + 1])),
    ];
    for bad in cases {
        let (status, error) = post(&app, &bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{}", error["error"]);
    }
    let (status, _) = send(&app, "POST", URI, Some(UPLOAD_TOKEN), Some("{".into())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let huge = " ".repeat(32 * 1024 * 1024 + 1);
    let (status, _) = send(&app, "POST", URI, Some(UPLOAD_TOKEN), Some(huge)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(store.hermes_usage_machines().unwrap().is_empty());
    // Empty cost labels are what Hermes leaves unset.
    let mut unset = change("/buckets/0/cost_status", json!(""));
    unset["buckets"][0]["cost_source"] = json!("");
    assert_eq!(post(&app, &unset).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_upload_replaces_only_its_own_machine_and_window() {
    let (app, _) = new_app();
    let first = body(
        "a",
        &day(20),
        &day(0),
        vec![
            bucket(&day(20), "old"),
            bucket(&day(6), "gone"),
            bucket(&day(0), "kept"),
        ],
    );
    assert_eq!(post(&app, &first).await.0, StatusCode::OK);
    let other = body("b", &day(6), &day(0), vec![bucket(&day(0), "kept")]);
    assert_eq!(post(&app, &other).await.0, StatusCode::OK);

    let next = body("a", &day(6), &day(0), vec![bucket(&day(0), "kept")]);
    // Sending the same window twice does not add up.
    for _ in 0..2 {
        assert_eq!(post(&app, &next).await.0, StatusCode::OK);
    }
    let month = usage(&app).await["periods"]["30_days"].take();
    // old 100 (outside the window) + kept from a and b.
    assert_eq!(month["tokens"], 300);
    assert_eq!(month["models"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn periods_sum_by_utc_day_and_trust_only_named_costs() {
    let (app, store) = new_app();
    let mut unknown_with_cost = bucket(&day(0), "mixed");
    unknown_with_cost["estimated_cost_usd"] = json!(9.0);
    let mut billed = priced(&day(0), "billed", 0.25);
    billed["cost_status"] = json!("actual");
    billed["actual_cost_usd"] = json!(0.25);
    let free = priced(&day(6), "free", 0.0);
    let buckets = vec![
        priced(&day(0), "mixed", 0.25),
        unknown_with_cost,
        billed,
        free,
        priced(&day(7), "week-edge", 1.0),
        priced(&day(29), "month-edge", 2.0),
        priced(&day(30), "too-old", 4.0),
    ];
    let (status, _) = post(&app, &body("vm", &day(30), &day(0), buckets)).await;
    assert_eq!(status, StatusCode::OK);

    let usage = usage(&app).await;
    let today = &usage["periods"]["today"];
    assert_eq!(today["since_day"], day(0));
    assert_eq!(today["tokens"], 300);
    assert_eq!(today["cost_usd"], 0.75);
    assert_eq!(today["cost_incomplete"], true);
    assert_eq!(today["unpriced_tokens"], 100);
    let models = today["models"].as_array().unwrap();
    assert_eq!(models[0]["model"], "billed");
    assert_eq!(models[1]["model"], "mixed");
    assert_eq!(models[1]["tokens"], 200);
    assert!(models[1].get("cost_source").is_none());
    let week = &usage["periods"]["7_days"];
    assert_eq!(
        (&week["tokens"], &week["cost_usd"]),
        (&json!(400), &json!(0.75))
    );
    let month = &usage["periods"]["30_days"];
    assert_eq!(month["cost_usd"], 3.75);
    assert_eq!(month["tokens"], 600);

    assert_eq!(usage["machines"][0]["name"], "vm");
    assert_eq!(usage["machines"][0]["stale"], false);
    let later = build_usage(&store, Utc::now() + chrono::Duration::hours(2)).unwrap();
    assert_eq!(later["machines"][0]["stale"], true);
}

#[derive(Default)]
struct Mock {
    status: u16,
    calls: usize,
}

async fn model_info(State(mock): State<Arc<Mutex<Mock>>>) -> Response {
    let status = {
        let mut mock = mock.lock().unwrap();
        mock.calls += 1;
        mock.status
    };
    if status != 200 {
        return (StatusCode::from_u16(status).unwrap(), PRICING_KEY).into_response();
    }
    Json(json!({ "data": [
        { "model_name": "deepseek-cheap",
          "model_info": { "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6,
                          "cache_read_input_token_cost": 1e-7 } },
        { "model_name": "auto-cloud", "model_info": {} },
    ]}))
    .into_response()
}

async fn mock_litellm() -> (LiteLlmPricing, Arc<Mutex<Mock>>) {
    let mock = Arc::new(Mutex::new(Mock {
        status: 200,
        calls: 0,
    }));
    let server = Router::new()
        .route("/model/info", get(model_info))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let pricing = LiteLlmPricing::new(&url, PRICING_KEY.to_string()).unwrap();
    (pricing, mock)
}

/// 1000 input, 2000 cache read, 500 cache write, 100 output (80 of them reasoning).
fn work(model: &str) -> Value {
    let mut bucket = bucket(&day(0), model);
    bucket["input_tokens"] = json!(1000);
    bucket["cache_read_tokens"] = json!(2000);
    bucket["cache_write_tokens"] = json!(500);
    bucket["output_tokens"] = json!(100);
    bucket["reasoning_tokens"] = json!(80);
    bucket
}

async fn upload_today(app: &Router, buckets: Vec<Value>) -> Value {
    let (status, _) = post(app, &body("vm", &day(0), &day(0), buckets)).await;
    assert_eq!(status, StatusCode::OK);
    let mut usage = usage(app).await;
    assert!(!usage.to_string().contains(PRICING_KEY));
    usage["periods"]["today"].take()
}

#[tokio::test]
async fn untrusted_costs_are_priced_by_alias_and_unknown_models_stay_unpriced() {
    let (pricing, mock) = mock_litellm().await;
    let app = app(Arc::new(Store::open_in_memory().unwrap()), Some(pricing));
    // Nothing to price: LiteLLM is not asked.
    upload_today(&app, vec![priced(&day(0), "deepseek-cheap", 0.1)]).await;
    assert_eq!(mock.lock().unwrap().calls, 0);

    // 1000*1e-6 + 2000*1e-7 + 500*1e-6 (no write rate) + 100*2e-6.
    for name in ["deepseek-cheap", "litellm/deepseek-cheap"] {
        let period = upload_today(&app, vec![work(name)]).await;
        let model = &period["models"][0];
        assert_eq!(model["cost_usd"], 0.0019, "{name}");
        assert_eq!(model["estimated_cost_usd"], 0.0019);
        assert_eq!(model["cost_source"], "litellm_estimated");
        assert_eq!(period["cost_incomplete"], false);
    }

    // A trusted part and an estimated part of one model add up.
    let period = upload_today(
        &app,
        vec![
            work("deepseek-cheap"),
            priced(&day(0), "deepseek-cheap", 0.1),
        ],
    )
    .await;
    assert_eq!(period["cost_usd"], 0.1019);
    assert_eq!(period["estimated_cost_usd"], 0.0019);

    let period = upload_today(&app, vec![work("auto-cloud"), work("mystery")]).await;
    assert_eq!(period["cost_usd"], 0.0);
    assert_eq!(period["unpriced_tokens"], 2 * 3600);
    assert_eq!(period["cost_incomplete"], true);
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_price_request_keeps_the_upload_and_the_key_out_of_the_log() {
    let log = Log::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let (pricing, mock) = mock_litellm().await;
    mock.lock().unwrap().status = 500;
    let app = app(Arc::new(Store::open_in_memory().unwrap()), Some(pricing));
    let period = upload_today(&app, vec![work("deepseek-cheap")]).await;
    assert_eq!(period["tokens"], 3600);
    assert_eq!(period["cost_incomplete"], true);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("HTTP 500"), "{text}");
    assert!(!text.contains(PRICING_KEY));
    // The next upload does not wait for LiteLLM again.
    upload_today(&app, vec![work("deepseek-cheap")]).await;
    assert_eq!(mock.lock().unwrap().calls, 1);
}
