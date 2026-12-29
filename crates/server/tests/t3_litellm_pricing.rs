//! Estimated cost of `litellm/` usage, against a mock `GET /model/info`.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_server::api::{router, AppState};
use lios_server::litellm_pricing::LiteLlmPricing;
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const APP_TOKEN: &str = "test-app-token-0123456789abcdef";
const UPLOAD_TOKEN: &str = "test-upload-token-0123456789abcd";
const PRICING_KEY: &str = "sk-test-pricing-key-must-not-be-logged";

#[derive(Default)]
struct Mock {
    status: u16,
    delay: Duration,
    input: f64,
    calls: usize,
}

type Shared = Arc<Mutex<Mock>>;

async fn model_info(State(mock): State<Shared>, headers: HeaderMap) -> Response {
    assert_eq!(
        headers["authorization"],
        format!("Bearer {PRICING_KEY}").as_str()
    );
    let (status, delay, input) = {
        let mut mock = mock.lock().unwrap();
        mock.calls += 1;
        (mock.status, mock.delay, mock.input)
    };
    tokio::time::sleep(delay).await;
    if status != 200 {
        return (StatusCode::from_u16(status).unwrap(), PRICING_KEY).into_response();
    }
    Json(json!({ "data": [
        { "model_name": "deepseek-cheap",
          "litellm_params": { "model": "openrouter/deepseek/flash" },
          "model_info": { "input_cost_per_token": input, "output_cost_per_token": 2e-6,
                          "cache_read_input_token_cost": 1e-7,
                          "cache_creation_input_token_cost": null } },
        { "model_name": "no-cache-rates",
          "model_info": { "input_cost_per_token": 1e-6, "output_cost_per_token": 2e-6 } },
        { "model_name": "auto-cloud",
          "litellm_params": { "model": "auto_router/complexity_router" },
          "model_info": { "input_cost_per_token": null, "output_cost_per_token": null } },
    ]}))
    .into_response()
}

async fn mock_litellm() -> (String, Shared) {
    let mock = Arc::new(Mutex::new(Mock {
        status: 200,
        input: 1e-6,
        ..Mock::default()
    }));
    let app = Router::new()
        .route("/model/info", get(model_info))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, mock)
}

fn app(store: Arc<Store>, pricing: Option<LiteLlmPricing>) -> Router {
    router(
        AppState::new(
            store,
            APP_TOKEN.to_string(),
            Duration::from_secs(1800),
            Tz::UTC,
        )
        .with_t3_upload_token(Some(UPLOAD_TOKEN.to_string()))
        .with_litellm_pricing(pricing),
    )
}

fn pricing(url: &str) -> LiteLlmPricing {
    LiteLlmPricing::new(url, PRICING_KEY.to_string()).unwrap()
}

/// 1000 uncached, 2000 cached, 500 cache creation, 100 output (80 of them reasoning).
fn unpriced(model: &str) -> Value {
    json!({
        "day": Utc::now().date_naive().to_string(), "provider": "pi", "model": model,
        "uncached_input_tokens": 1000, "cached_input_tokens": 2000,
        "cache_creation_tokens": 500, "output_tokens": 100, "reasoning_tokens": 80,
        "cost_usd": 0.0, "unpriced_tokens": 3600,
    })
}

async fn send(app: &Router, method: &str, token: &str, body: Option<Value>) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri("/v1/t3-usage")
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

/// Upload the buckets as today's and return today's period.
async fn upload(app: &Router, buckets: Vec<Value>) -> Value {
    let today = Utc::now().date_naive().to_string();
    let body = json!({ "machine": "laptop", "since_day": today, "until_day": today,
                       "buckets": buckets });
    let (status, _) = send(app, "POST", UPLOAD_TOKEN, Some(body)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, mut usage) = send(app, "GET", APP_TOKEN, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!usage.to_string().contains(PRICING_KEY));
    usage["periods"]["today"].take()
}

fn model<'a>(period: &'a Value, name: &str) -> &'a Value {
    period["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["model"] == name)
        .unwrap()
}

#[tokio::test]
async fn aliases_with_rates_are_estimated_and_others_stay_unpriced() {
    let (url, _) = mock_litellm().await;
    let store = Arc::new(Store::open_in_memory().unwrap());
    let app = app(store.clone(), Some(pricing(&url)));

    // 1000*1e-6 + 2000*1e-7 + 500*1e-6 (no creation rate) + 100*2e-6; reasoning not added.
    let period = upload(&app, vec![unpriced("litellm/deepseek-cheap")]).await;
    let priced = model(&period, "litellm/deepseek-cheap");
    assert_eq!(priced["cost_usd"], 0.0019);
    assert_eq!(priced["estimated_cost_usd"], 0.0019);
    assert_eq!(priced["cost_source"], "litellm_estimated");
    assert_eq!(priced["unpriced_tokens"], 0);
    assert_eq!(period["cost_usd"], 0.0019);
    assert_eq!(period["cost_incomplete"], false);

    // T3's own figures are kept beside the estimate.
    let day = Utc::now().date_naive().to_string();
    let row = store.t3_usage_rows(&day, &day).unwrap().remove(0);
    assert_eq!((row.cost_usd, row.unpriced_tokens), (0.0, 3600));
    assert!(row.estimated_cost_usd.is_some());

    let mut partly = unpriced("litellm/no-cache-rates");
    partly["cost_usd"] = json!(0.5);
    partly["unpriced_tokens"] = json!(10);
    let period = upload(
        &app,
        vec![
            unpriced("litellm/auto-cloud"),
            unpriced("litellm/unknown"),
            unpriced("other/deepseek-cheap"),
            partly,
        ],
    )
    .await;
    for name in [
        "litellm/auto-cloud",
        "litellm/unknown",
        "other/deepseek-cheap",
    ] {
        assert_eq!(model(&period, name)["cost_usd"], 0.0);
        assert!(model(&period, name).get("cost_source").is_none());
    }
    // Priced by T3 in part: left alone.
    assert_eq!(model(&period, "litellm/no-cache-rates")["cost_usd"], 0.5);
    assert_eq!(period["cost_incomplete"], true);
    assert_eq!(period["unpriced_tokens"], 3 * 3600 + 10);
}

#[tokio::test]
async fn missing_cache_rates_fall_back_to_the_input_rate() {
    let (url, _) = mock_litellm().await;
    let app = app(
        Arc::new(Store::open_in_memory().unwrap()),
        Some(pricing(&url)),
    );
    // 3500 input-side tokens at 1e-6 and 100 output at 2e-6.
    let period = upload(&app, vec![unpriced("litellm/no-cache-rates")]).await;
    assert_eq!(period["cost_usd"], 0.0037);
}

#[tokio::test]
async fn rates_are_cached_until_they_expire() {
    let (url, mock) = mock_litellm().await;
    let ttl = Duration::from_millis(500);
    let app = app(
        Arc::new(Store::open_in_memory().unwrap()),
        Some(pricing(&url).with_ttl(ttl)),
    );
    let buckets = || vec![unpriced("litellm/deepseek-cheap")];
    assert_eq!(upload(&app, buckets()).await["cost_usd"], 0.0019);
    mock.lock().unwrap().input = 3e-6;
    assert_eq!(upload(&app, buckets()).await["cost_usd"], 0.0019);
    assert_eq!(mock.lock().unwrap().calls, 1);
    tokio::time::sleep(ttl).await;
    // 1000*3e-6 + 2000*1e-7 + 500*3e-6 + 100*2e-6
    assert_eq!(upload(&app, buckets()).await["cost_usd"], 0.0049);
    assert_eq!(mock.lock().unwrap().calls, 2);
}

#[tokio::test]
async fn no_request_without_a_key_or_an_unpriced_alias() {
    let (url, mock) = mock_litellm().await;
    let store = Arc::new(Store::open_in_memory().unwrap());
    let without = app(store.clone(), None);
    let period = upload(&without, vec![unpriced("litellm/deepseek-cheap")]).await;
    assert_eq!(period["cost_usd"], 0.0);
    assert_eq!(period["cost_incomplete"], true);

    let with = app(store, Some(pricing(&url)));
    upload(&with, vec![unpriced("claude-x")]).await;
    assert_eq!(mock.lock().unwrap().calls, 0);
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
async fn failures_leave_usage_unpriced_and_the_key_out_of_the_log() {
    let log = Log::default();
    let writer = log.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish(),
    );
    let (url, mock) = mock_litellm().await;
    let store = Arc::new(Store::open_in_memory().unwrap());
    // Without caching, so that every status is asked for.
    let uncached = pricing(&url).with_ttl(Duration::ZERO);
    let app_under_test = app(store.clone(), Some(uncached));
    let buckets = || vec![unpriced("litellm/deepseek-cheap")];

    for status in [403, 500, 302] {
        mock.lock().unwrap().status = status;
        let period = upload(&app_under_test, buckets()).await;
        assert_eq!(period["cost_usd"], 0.0, "status {status}");
        assert_eq!(period["cost_incomplete"], true);
    }
    // Slower than the request timeout.
    {
        let mut mock = mock.lock().unwrap();
        mock.status = 200;
        mock.delay = Duration::from_secs(8);
    }
    let period = upload(&app_under_test, buckets()).await;
    assert_eq!(period["cost_incomplete"], true);

    // Nothing listens on port 9.
    let unreachable = app(store, Some(pricing("http://127.0.0.1:9")));
    let period = upload(&unreachable, buckets()).await;
    assert_eq!(period["cost_incomplete"], true);

    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("HTTP 403"), "{text}");
    assert!(!text.contains(PRICING_KEY));
}
