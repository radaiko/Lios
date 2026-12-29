//! Actual cost of an auto router, against a mock `/model/info` and `/user/daily/activity`.

use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_server::api::{router, AppState};
use lios_server::litellm_pricing::LiteLlmPricing;
use lios_server::litellm_spend::{parse_spend_keys, LiteLlmSpend};
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_TOKEN: &str = "test-app-token-0123456789abcdef";
const UPLOAD_TOKEN: &str = "test-upload-token-0123456789abcd";
const PRICING_KEY: &str = "sk-test-pricing-key-must-not-be-logged";
const SPEND_KEY: &str = "sk-test-spend-key-must-not-be-logged";
const KEYS: &str = r#"{"box": ["aaaaaaaaaaaa", "BBBBBBBBBBBB"], "idle": ["dddddddddddd"]}"#;

fn hash(c: char) -> String {
    c.to_string().repeat(64)
}

fn day(back: i64) -> String {
    (Utc::now().date_naive() - chrono::Duration::days(back)).to_string()
}

/// A day with one model group; `keys` are (hash, spend).
fn activity_day(date: &str, group: &str, keys: &[(String, Value)]) -> Value {
    let breakdown: serde_json::Map<String, Value> = keys
        .iter()
        .map(|(hash, spend)| (hash.clone(), json!({ "metrics": { "spend": spend } })))
        .collect();
    json!({ "date": date, "metrics": {}, "breakdown": { "model_groups": {
        group: { "metrics": { "spend": 99.0 }, "api_key_breakdown": breakdown } } } })
}

#[derive(Default)]
struct Mock {
    status: u16,
    /// One response per page.
    pages: Vec<Value>,
    queries: Vec<String>,
}

type Shared = Arc<Mutex<Mock>>;

async fn model_info(headers: HeaderMap) -> Json<Value> {
    assert_eq!(headers["authorization"], format!("Bearer {PRICING_KEY}"));
    Json(json!({ "data": [
        { "model_name": "deepseek-cheap",
          "model_info": { "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6 } },
        { "model_name": "auto-cloud", "model_info": {} },
    ]}))
}

async fn activity(
    State(mock): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<std::collections::BTreeMap<String, String>>,
) -> Response {
    assert_eq!(headers["authorization"], format!("Bearer {SPEND_KEY}"));
    let mut mock = mock.lock().unwrap();
    mock.queries.push(format!(
        "{} {} {}",
        query["start_date"], query["end_date"], query["page"]
    ));
    if mock.status != 200 {
        return (StatusCode::from_u16(mock.status).unwrap(), SPEND_KEY).into_response();
    }
    let page: usize = query["page"].parse().unwrap();
    Json(mock.pages[page - 1].clone()).into_response()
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

/// One log for all tests: a per-thread subscriber can miss events that another test's
/// thread reached first.
fn log() -> Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let writer = log.clone();
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .init();
        log
    })
    .clone()
}

async fn setup_with(keys: &str, ttl: Duration, days: Vec<Value>) -> (Router, Shared) {
    log();
    let mock = Arc::new(Mutex::new(Mock {
        status: 200,
        pages: vec![json!({ "results": days, "metadata": { "has_more": false } })],
        queries: Vec::new(),
    }));
    let server = Router::new()
        .route("/model/info", get(model_info))
        .route("/user/daily/activity", get(activity))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let spend = LiteLlmSpend::new(&url, SPEND_KEY.to_string(), parse_spend_keys(keys).unwrap())
        .unwrap()
        .with_ttl(ttl);
    let pricing = LiteLlmPricing::new(&url, PRICING_KEY.to_string())
        .unwrap()
        .with_spend(Some(spend));
    let app = router(
        AppState::new(
            Arc::new(Store::open_in_memory().unwrap()),
            APP_TOKEN.to_string(),
            Duration::from_secs(1800),
            Tz::UTC,
        )
        .with_t3_upload_token(Some(UPLOAD_TOKEN.to_string()))
        .with_hermes_upload_token(Some(UPLOAD_TOKEN.to_string()))
        .with_litellm_pricing(Some(pricing)),
    );
    (app, mock)
}

async fn setup(days: Vec<Value>) -> (Router, Shared) {
    setup_with(KEYS, Duration::from_secs(3600), days).await
}

fn t3(date: &str, model: &str, tokens: u64) -> Value {
    json!({
        "day": date, "provider": "pi", "model": model,
        "uncached_input_tokens": tokens, "cached_input_tokens": 0,
        "cache_creation_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0,
        "cost_usd": 0.0, "unpriced_tokens": tokens,
    })
}

fn hermes(date: &str, provider: &str, model: &str) -> Value {
    json!({
        "day": date, "provider": provider, "model": model,
        "input_tokens": 100, "output_tokens": 0, "cache_read_tokens": 0,
        "cache_write_tokens": 0, "reasoning_tokens": 0,
        "estimated_cost_usd": 0.0, "actual_cost_usd": 0.0,
        "cost_status": "unknown", "cost_source": "none",
    })
}

async fn send(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let token = if method == "POST" {
        UPLOAD_TOKEN
    } else {
        APP_TOKEN
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("Authorization", format!("Bearer {token}"))
        .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Upload the last 7 days of `machine` and return the 7-day period.
async fn upload(app: &Router, path: &str, machine: &str, buckets: Vec<Value>) -> Value {
    let body = json!({ "machine": machine, "since_day": day(6), "until_day": day(0),
                       "buckets": buckets });
    let (status, _) = send(app, "POST", path, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, mut usage) = send(app, "GET", path, None).await;
    assert_eq!(status, StatusCode::OK);
    usage["periods"]["7_days"].take()
}

const T3: &str = "/v1/t3-usage";
const HERMES: &str = "/v1/hermes-usage";

#[tokio::test]
async fn an_auto_router_costs_what_the_machines_keys_spent() {
    let (app, _) = setup(vec![
        activity_day(
            &day(1),
            "auto-cloud",
            &[
                (hash('a'), json!(0.1)),
                (hash('b'), json!(0.02)),
                (hash('c'), json!(5.0)),
            ],
        ),
        // A spend of zero is a price.
        activity_day(&day(2), "auto-cloud", &[(hash('a'), json!(0.0))]),
    ])
    .await;
    let period = upload(
        &app,
        T3,
        "box",
        vec![
            t3(&day(1), "litellm/auto-cloud", 500),
            t3(&day(2), "litellm/auto-cloud", 10),
        ],
    )
    .await;
    let model = &period["models"][0];
    assert_eq!(model["cost_usd"], 0.12);
    assert_eq!(model["litellm_spend_usd"], 0.12);
    assert_eq!(model["cost_source"], "litellm_spend");
    assert!(model.get("estimated_cost_usd").is_none());
    assert_eq!(model["unpriced_tokens"], 0);
    assert_eq!(period["estimated_cost_usd"], 0.0);
    assert_eq!(period["cost_incomplete"], false);

    // Rates come first: the estimate, not the spend.
    let period = upload(
        &app,
        T3,
        "box",
        vec![t3(&day(1), "litellm/deepseek-cheap", 1000)],
    )
    .await;
    assert_eq!(period["models"][0]["cost_source"], "litellm_estimated");
    assert_eq!(period["cost_usd"], 0.001);
}

#[tokio::test]
async fn without_a_day_group_or_key_the_usage_stays_unpriced() {
    let (app, _) = setup(vec![
        activity_day(&day(1), "other", &[(hash('a'), json!(1.0))]),
        activity_day(&day(2), "auto-cloud", &[(hash('c'), json!(1.0))]),
        activity_day(&day(3), "auto-cloud", &[(hash('a'), Value::Null)]),
        activity_day(&day(4), "auto-cloud", &[(hash('a'), json!("1.0"))]),
        // Not a full hash, though it starts with a configured prefix.
        activity_day(&day(5), "auto-cloud", &[("a".repeat(12), json!(1.0))]),
    ])
    .await;
    let buckets: Vec<Value> = (0..6)
        .map(|back| t3(&day(back), "litellm/auto-cloud", 100))
        .collect();
    let period = upload(&app, T3, "box", buckets).await;
    assert_eq!(period["cost_usd"], 0.0);
    assert_eq!(period["unpriced_tokens"], 600);
    assert_eq!(period["cost_incomplete"], true);
    assert!(period["models"][0].get("cost_source").is_none());
}

#[tokio::test]
async fn an_unmapped_machine_stays_unpriced() {
    let (app, _) = setup(vec![activity_day(
        &day(0),
        "auto-cloud",
        &[(hash('a'), json!(1.0))],
    )])
    .await;
    for machine in ["idle", "stranger"] {
        let buckets = vec![t3(&day(0), "litellm/auto-cloud", 100)];
        let period = upload(&app, T3, machine, buckets).await;
        assert_eq!(period["cost_incomplete"], true, "{machine}");
    }
}

#[tokio::test]
async fn hermes_is_priced_once_per_day_and_only_through_litellm() {
    let (app, _) = setup(vec![activity_day(
        &day(0),
        "auto-cloud",
        &[(hash('a'), json!(0.3))],
    )])
    .await;
    // The same day and alias in two buckets shares the spend.
    let mut second = hermes(&day(0), "litellm", "litellm/auto-cloud");
    second["cost_status"] = json!("");
    let period = upload(
        &app,
        HERMES,
        "box",
        vec![hermes(&day(0), "litellm", "auto-cloud"), second],
    )
    .await;
    assert_eq!(period["cost_usd"], 0.3);
    assert_eq!(period["cost_incomplete"], false);
    for model in period["models"].as_array().unwrap() {
        assert_eq!(model["cost_usd"], 0.15);
        assert_eq!(model["cost_source"], "litellm_spend");
    }

    let direct = hermes(&day(0), "openrouter", "auto-cloud");
    let period = upload(&app, HERMES, "box", vec![direct]).await;
    assert_eq!(period["cost_usd"], 0.0);
    assert_eq!(period["cost_incomplete"], true);
}

#[tokio::test]
async fn pages_are_added_up_and_the_range_is_cached() {
    let (app, mock) = setup(Vec::new()).await;
    let page = |spend: f64, more: bool| {
        json!({ "results": [activity_day(&day(0), "auto-cloud", &[(hash('a'), json!(spend))])],
                "metadata": { "has_more": more } })
    };
    mock.lock().unwrap().pages = vec![page(0.25, true), page(0.5, false)];
    let buckets = || vec![t3(&day(0), "litellm/auto-cloud", 100)];
    assert_eq!(upload(&app, T3, "box", buckets()).await["cost_usd"], 0.75);
    assert_eq!(upload(&app, T3, "box", buckets()).await["cost_usd"], 0.75);
    let today = day(0);
    assert_eq!(
        mock.lock().unwrap().queries,
        [format!("{today} {today} 1"), format!("{today} {today} 2")]
    );
}

#[tokio::test]
async fn failures_and_malformed_answers_keep_the_upload_and_log_no_key() {
    let log = log();
    let (app, mock) = setup_with(KEYS, Duration::ZERO, Vec::new()).await;
    let buckets = || vec![t3(&day(0), "litellm/auto-cloud", 100)];
    for status in [403, 500, 302] {
        mock.lock().unwrap().status = status;
        let period = upload(&app, T3, "box", buckets()).await;
        assert_eq!(period["cost_incomplete"], true, "status {status}");
    }
    mock.lock().unwrap().status = 200;
    for body in [
        json!({}),
        json!({ "results": "no" }),
        json!({ "results": [{}] }),
        json!({ "results": [{ "date": day(0), "breakdown": { "model_groups": { "auto-cloud": 1 } } }] }),
    ] {
        mock.lock().unwrap().pages = vec![body.clone()];
        let period = upload(&app, T3, "box", buckets()).await;
        assert_eq!(period["cost_incomplete"], true, "{body}");
    }
    // An unmatched key is named by the start of its hash.
    mock.lock().unwrap().pages = vec![json!({ "results": [activity_day(
        &day(0), "auto-cloud", &[(hash('c'), json!(1.0))])] })];
    upload(&app, T3, "box", buckets()).await;

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("HTTP 403"), "{text}");
    assert!(text.contains("keys there: cccccccccccc)"), "{text}");
    assert!(!text.contains(&hash('c')), "{text}");
    assert!(!text.contains(SPEND_KEY));
    assert!(!text.contains(PRICING_KEY));
}

#[tokio::test]
async fn a_failed_lookup_is_remembered() {
    let (app, mock) = setup(Vec::new()).await;
    mock.lock().unwrap().status = 500;
    let buckets = || vec![t3(&day(0), "litellm/auto-cloud", 100)];
    upload(&app, T3, "box", buckets()).await;
    upload(&app, T3, "box", buckets()).await;
    assert_eq!(mock.lock().unwrap().queries.len(), 1);
}

#[test]
fn spend_keys_are_hash_prefixes_of_one_machine_each() {
    let keys = parse_spend_keys(r#"{" box ": ["ABCDEF012345", "abcdef0123456789"]}"#).unwrap();
    assert_eq!(keys["box"], ["abcdef012345", "abcdef0123456789"]);
    assert!(parse_spend_keys("{}").unwrap().is_empty());
    for bad in [
        "[]",
        "not json",
        r#"{"box": "abcdef012345"}"#,
        r#"{"box": ["abcdef01234"]}"#,
        r#"{"box": ["sk-abcdef012345"]}"#,
        r#"{"a": ["abcdef012345"], "b": ["abcdef0123456789"]}"#,
    ] {
        assert!(parse_spend_keys(bad).is_err(), "{bad}");
    }
    let err = parse_spend_keys(r#"{"box": ["sk-secret-pasted"]}"#).unwrap_err();
    assert!(!err.contains("sk-secret"), "{err}");
}
