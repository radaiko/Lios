//! Car and Solar against a mock Home Assistant. Every entity id is invented.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::ha::day_start;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, InstanceDefault, Registry};
use lios_server::home::HomeService;
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";
const HA_TOKEN: &str = "ha-secret-token";
const TZ: Tz = chrono_tz::Europe::Vienna;

#[derive(Default)]
struct Ha {
    states: Vec<Value>,
    /// statistic id -> (hour start, change, counter at the end)
    statistics: Vec<(String, DateTime<Utc>, f64, f64)>,
    /// `(period, start, end)` of every statistics request.
    requests: Vec<(String, DateTime<Utc>, DateTime<Utc>)>,
    /// Every HTTP request, to show that nothing is written.
    methods: Vec<(Method, String)>,
}

type Shared = Arc<Mutex<Ha>>;

async fn http(
    State(ha): State<Shared>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    ha.lock()
        .unwrap()
        .methods
        .push((method, uri.path().to_string()));
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok());
    if auth != Some(&format!("Bearer {HA_TOKEN}")) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if uri.path() != "/api/states" {
        return StatusCode::NOT_FOUND.into_response();
    }
    axum::Json(ha.lock().unwrap().states.clone()).into_response()
}

async fn socket(State(ha): State<Shared>, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| serve_socket(socket, ha))
}

async fn say(socket: &mut WebSocket, value: Value) {
    let _ = socket.send(Message::Text(value.to_string().into())).await;
}

async fn serve_socket(mut socket: WebSocket, ha: Shared) {
    say(&mut socket, json!({ "type": "auth_required" })).await;
    let mut authenticated = false;
    while let Some(Ok(message)) = socket.recv().await {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        if !authenticated {
            authenticated = request["access_token"] == HA_TOKEN;
            let kind = if authenticated {
                "auth_ok"
            } else {
                "auth_invalid"
            };
            say(&mut socket, json!({ "type": kind })).await;
            continue;
        }
        assert_eq!(request["type"], "recorder/statistics_during_period");
        let at = |key: &str| {
            DateTime::parse_from_rfc3339(request[key].as_str().unwrap())
                .unwrap()
                .with_timezone(&Utc)
        };
        let (from, to) = (at("start_time"), at("end_time"));
        let period = request["period"].as_str().unwrap().to_string();
        let id = request["statistic_ids"][0].as_str().unwrap().to_string();
        let rows: Vec<Value> = {
            let mut ha = ha.lock().unwrap();
            ha.requests.push((period.clone(), from, to));
            let mut rows: Vec<_> = ha
                .statistics
                .iter()
                .filter(|(i, start, ..)| *i == id && *start >= from && *start < to)
                .collect();
            rows.sort_by_key(|r| r.1);
            if period == "month" {
                rows.truncate(1);
                rows.iter()
                    .map(|(_, start, change, state)| {
                        let day = start.with_timezone(&TZ).date_naive();
                        let first = day.with_day(1).unwrap();
                        json!({ "start": day_start(first, TZ).timestamp_millis(),
                                "change": change, "state": state })
                    })
                    .collect()
            } else {
                rows.iter()
                    .map(|(_, start, change, state)| {
                        json!({ "start": start.timestamp_millis(), "change": change, "state": state })
                    })
                    .collect()
            }
        };
        let result = if rows.is_empty() {
            json!({})
        } else {
            json!({ id: rows })
        };
        say(
            &mut socket,
            json!({ "id": request["id"], "type": "result", "success": true, "result": result }),
        )
        .await;
    }
}

async fn mock() -> (String, Shared) {
    let ha = Shared::default();
    let app = Router::new()
        .route("/api/websocket", axum::routing::get(socket))
        .fallback(http)
        .with_state(ha.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), ha)
}

fn entity(id: &str, state: &str, attributes: Value) -> Value {
    reported(id, state, attributes, Utc::now())
}

fn reported(id: &str, state: &str, attributes: Value, at: DateTime<Utc>) -> Value {
    json!({ "entity_id": id, "state": state, "attributes": attributes,
            "last_updated": at.to_rfc3339(), "last_reported": at.to_rfc3339() })
}

fn unit(unit: &str) -> Value {
    json!({ "unit_of_measurement": unit })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lios-home-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Lios {
    app: Router,
    home: Arc<HomeService>,
    store: Arc<Store>,
    dir: PathBuf,
}

/// A server whose environment names the given instances.
fn lios(tag: &str, instances: &[(&str, &str)]) -> Lios {
    let dir = temp_dir(tag);
    let defaults = ConnectorDefaults {
        openrouter_api_key: None,
        openrouter_management_key: None,
        openrouter_base_url: None,
        litellm_base_url: None,
        litellm_api_key: None,
        claude: ClaudeConnector::new(ClaudeCli::new(dir.join("claude"), dir.join("c"))),
        codex_store: CodexAuthStore::new(dir.join("codex.json")),
        codex_endpoints: CodexEndpoints::default(),
        mail_url: None,
        mail_token: None,
        mail_accounts: Vec::new(),
        ai_base_url: None,
        ai_key: None,
        ai_model: None,
        ha_instances: instances
            .iter()
            .map(|(name, url)| InstanceDefault {
                name: name.to_string(),
                url: Some(url.to_string()),
                token: Some(HA_TOKEN.to_string()),
            })
            .collect(),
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
    };
    let registry = Arc::new(Registry::load(dir.join("settings.json"), defaults).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let home = Arc::new(HomeService::new(
        registry.clone(),
        store.clone(),
        reqwest::Client::new(),
        TZ,
        Duration::from_secs(86_400),
    ));
    let state = AppState::new(
        store.clone(),
        TOKEN.to_string(),
        Duration::from_secs(1800),
        TZ,
    )
    .with_registry(registry)
    .with_home(home.clone());
    Lios {
        app: router(state),
        home,
        store,
        dir,
    }
}

impl Lios {
    async fn send(&self, method: &str, uri: &str, body: Value) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn get(&self, uri: &str) -> Value {
        let (status, body) = self.send("GET", uri, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains(HA_TOKEN));
        serde_json::from_str(&body).unwrap()
    }

    /// Change one instance's settings.
    async fn set(&self, instance: &str, change: Value) -> (StatusCode, String) {
        let (status, body) = self
            .send(
                "PUT",
                "/v1/connectors/homeassistant",
                json!({ "instances": { instance: change } }),
            )
            .await;
        assert!(!body.contains(HA_TOKEN));
        (status, body)
    }

    async fn map(&self, instance: &str, roles: Value) {
        let (status, body) = self.set(instance, json!({ "roles": roles })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

fn car_states() -> Vec<Value> {
    let long_ago = Utc::now() - chrono::Duration::days(3);
    vec![
        entity("sensor.demo_car_battery", "64", unit("%")),
        reported("sensor.demo_car_range", "301", unit("km"), long_ago),
        entity("binary_sensor.demo_car_charging", "on", json!({})),
        entity("sensor.demo_car_charger_power", "11040", unit("W")),
        entity("sensor.demo_car_odometer", "unavailable", json!({})),
        reported(
            "lock.demo_car_doors",
            "locked",
            json!({ "friendly_name": "Doors" }),
            long_ago,
        ),
        entity(
            "binary_sensor.demo_car_window",
            "on",
            json!({ "friendly_name": "Window" }),
        ),
        entity(
            "device_tracker.demo_car",
            "not_home",
            json!({ "latitude": 48.5, "longitude": 14.5 }),
        ),
    ]
}

fn car_roles() -> Value {
    json!({
        "car_battery": ["sensor.demo_car_battery"],
        "car_range": ["sensor.demo_car_range"],
        "car_charging_state": ["binary_sensor.demo_car_charging"],
        "car_charging_power": ["sensor.demo_car_charger_power"],
        "car_odometer": ["sensor.demo_car_odometer"],
        "car_locks": ["lock.demo_car_doors"],
        "car_openings": ["binary_sensor.demo_car_window", "binary_sensor.demo_car_gone"],
        "car_location": ["device_tracker.demo_car"],
    })
}

#[tokio::test]
async fn two_instances_with_partial_mappings_and_unreadable_entities() {
    let (url, ha) = mock().await;
    ha.lock().unwrap().states = car_states();
    ha.lock()
        .unwrap()
        .states
        .push(entity("sensor.demo_pv_power", "2500", unit("W")));
    let lios = lios("read", &[("north", &url), ("south", &url)]);

    // Nothing mapped: nothing to show, but the instances are checked.
    lios.home.poll(Utc::now()).await;
    assert_eq!(lios.get("/v1/car").await["sources"], json!([]));

    lios.map("north", car_roles()).await;
    lios.map("south", json!({ "solar_power": ["sensor.demo_pv_power"] }))
        .await;

    let car = lios.get("/v1/car").await;
    assert_eq!(car["sources"].as_array().unwrap().len(), 1);
    let source = &car["sources"][0];
    assert_eq!(
        (&source["source"], &source["status"]),
        (&json!("north"), &json!("ok"))
    );
    let v = &source["values"];
    assert_eq!(v["battery_percent"]["value"], 64.0);
    assert_eq!(v["range"]["state"], "stale");
    assert_eq!(v["range"]["unit"], "km");
    assert_eq!(v["charging_state"]["value"], "charging");
    assert_eq!(v["charging_power_kw"]["value"], 11.04);
    assert_eq!(v["odometer"]["state"], "failed");
    assert_eq!(v["odometer"]["value"], Value::Null);
    assert_eq!(v["odometer"]["reason"], "the entity is unavailable");
    assert_eq!(v["charged_today_kwh"]["state"], "not_configured");
    assert_eq!(v["charged_today_kwh"]["value"], Value::Null);
    // A lock that has not changed for days is still locked.
    assert_eq!(v["locks"]["state"], "ok");
    assert_eq!(v["locks"]["value"][0]["open"], false);
    // One window is open; the other sensor is missing, which the reason says.
    assert_eq!(v["openings"]["state"], "ok");
    assert_eq!(v["openings"]["value"][0]["open"], true);
    assert_eq!(v["openings"]["value"][1]["open"], Value::Null);
    assert_eq!(v["location"]["value"]["name"], "Away");
    assert_eq!(v["location"]["value"]["latitude"], 48.5);
    // No odometer reading, so no day is recorded.
    assert_eq!(source["odometer_daily"], json!([]));

    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"].as_array().unwrap().len(), 1);
    let v = &solar["sources"][0]["values"];
    assert_eq!(v["power_kw"]["value"], 2.5);
    assert_eq!(v["today_kwh"]["state"], "not_configured");
    assert_eq!(solar["sources"][0]["daily"], json!([]));

    // All closed is only claimed when every sensor says so.
    ha.lock().unwrap().states[6]["state"] = json!("off");
    lios.home.poll(Utc::now()).await;
    let car = lios.get("/v1/car").await;
    assert_eq!(car["sources"][0]["values"]["openings"]["state"], "failed");

    let methods = &ha.lock().unwrap().methods;
    assert!(methods
        .iter()
        .all(|(m, path)| *m == Method::GET && path == "/api/states"));
}

/// Hourly statistics of a lifetime counter from `first` up to yesterday: 1 kWh at
/// local 00:00 and 2 kWh at 12:00 of every day but `gap`.
fn history(ha: &Shared, id: &str, first: NaiveDate, today: NaiveDate, gap: NaiveDate) -> f64 {
    let mut counter = 1000.0;
    let mut ha = ha.lock().unwrap();
    let mut date = first;
    while date < today {
        if date != gap {
            for (hour, kwh) in [(0, 1.0), (12, 2.0), (23, 0.0)] {
                counter += kwh;
                let start = TZ
                    .from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap())
                    .earliest()
                    .unwrap()
                    .with_timezone(&Utc);
                ha.statistics.push((id.to_string(), start, kwh, counter));
            }
        }
        date = date.succ_opt().unwrap();
    }
    counter
}

#[tokio::test]
async fn solar_history_is_read_in_pages_and_today_comes_from_the_lifetime_counter() {
    let (url, ha) = mock().await;
    // Past the settle time, so yesterday is finished whatever the time of the test.
    let now = Utc::now();
    let today = now.with_timezone(&TZ).date_naive();
    let noon = day_start(today, TZ) + chrono::Duration::hours(12);
    let first = today - chrono::Duration::days(75);
    let gap = today - chrono::Duration::days(3);
    let counter = history(&ha, "sensor.demo_pv_total", first, today, gap);
    ha.lock().unwrap().states = vec![
        entity("sensor.demo_pv_today", "unavailable", json!({})),
        entity(
            "sensor.demo_pv_total",
            &format!("{}", (counter + 4.5) / 1000.0),
            unit("MWh"),
        ),
    ];
    let lios = lios("backfill", &[("north", &url)]);
    lios.map(
        "north",
        json!({
            "solar_energy_today": ["sensor.demo_pv_today"],
            "solar_energy_total": ["sensor.demo_pv_total"],
        }),
    )
    .await;
    lios.home.poll(noon).await;

    let all = lios
        .store
        .daily_values("ha:north", "solar_kwh", first)
        .unwrap();
    // Every day with statistics and today; the gap stays missing.
    assert_eq!(all.len(), 75);
    assert!(all.iter().all(|d| d.date != gap));
    assert!(all
        .iter()
        .filter(|d| d.date < today)
        .all(|d| d.value == 3.0));
    assert_eq!(all.last().unwrap().date, today);
    assert_eq!(all.last().unwrap().value, 4.5);

    let pages: Vec<_> = {
        let ha = ha.lock().unwrap();
        ha.requests
            .iter()
            // The midnight reading for today's value covers one day.
            .filter(|(p, from, to)| p == "hour" && *to - *from > chrono::Duration::days(2))
            .cloned()
            .collect()
    };
    assert!(pages.len() >= 3, "{pages:?}");
    assert!(pages
        .iter()
        .all(|(_, from, to)| *to - *from <= chrono::Duration::days(32)));

    let solar = lios.get("/v1/solar").await;
    let source = &solar["sources"][0];
    assert_eq!(source["values"]["today_kwh"]["value"], 4.5);
    assert_eq!(source["daily"].as_array().unwrap().len(), 29);
    assert_eq!(source["history_error"], Value::Null);

    // Read once: the next sync asks only for the midnight reading.
    ha.lock().unwrap().requests.clear();
    lios.home.poll(noon).await;
    assert_eq!(ha.lock().unwrap().requests.len(), 1);
}

#[tokio::test]
async fn today_counter_charging_and_odometer_are_recorded_per_day() {
    let (url, ha) = mock().await;
    let today = Utc::now().with_timezone(&TZ).date_naive();
    let counter = history(
        &ha,
        "sensor.demo_wallbox_total",
        today - chrono::Duration::days(2),
        today,
        today,
    );
    ha.lock().unwrap().states = vec![
        entity("sensor.demo_pv_today", "7500", unit("Wh")),
        entity(
            "sensor.demo_wallbox_total",
            &format!("{}", counter + 12.0),
            unit("kWh"),
        ),
        entity("sensor.demo_car_odometer", "12345", unit("km")),
    ];
    let lios = lios("charging", &[("north", &url)]);
    lios.map(
        "north",
        json!({
            "solar_energy_today": ["sensor.demo_pv_today"],
            "car_charged_energy": ["sensor.demo_wallbox_total"],
            "car_odometer": ["sensor.demo_car_odometer"],
        }),
    )
    .await;
    lios.home.poll(Utc::now()).await;
    let car = lios.get("/v1/car").await;
    let source = &car["sources"][0];
    assert_eq!(source["values"]["charged_today_kwh"]["value"], 12.0);
    assert_eq!(source["odometer_daily"][0]["value"], 12345.0);
    let last = source["charged_daily"].as_array().unwrap().last().unwrap();
    assert_eq!(
        (&last["date"], &last["value"]),
        (&json!(today.to_string()), &json!(12.0))
    );
    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"][0]["values"]["today_kwh"]["value"], 7.5);

    // Yesterday's last reading of a today counter is not today's.
    ha.lock().unwrap().states[0] = reported(
        "sensor.demo_pv_today",
        "9",
        unit("kWh"),
        day_start(today, TZ) - chrono::Duration::minutes(5),
    );
    lios.home.poll(Utc::now()).await;
    let solar = lios.get("/v1/solar").await;
    let reading = &solar["sources"][0]["values"]["today_kwh"];
    assert_eq!(
        (&reading["state"], &reading["value"]),
        (&json!("failed"), &Value::Null)
    );
}

#[tokio::test]
async fn settings_apply_at_once_and_secrets_are_write_only() {
    let (url, ha) = mock().await;
    ha.lock().unwrap().states = vec![entity("sensor.demo_pv_power", "1", unit("kW"))];
    let lios = lios("settings", &[("north", "http://127.0.0.1:9")]);
    let roles = json!({ "solar_power": ["sensor.demo_pv_power"] });

    // The server's address does not answer.
    lios.map("north", roles.clone()).await;
    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"][0]["status"], "failed");
    assert_eq!(solar["sources"][0]["values"], Value::Null);

    // The server token is not sent to an address chosen in the app.
    let (status, body) = lios.set("north", json!({ "values": { "url": url } })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // A value from the app wins, and applies without a restart.
    let change = json!({ "values": { "url": url, "token": HA_TOKEN } });
    assert_eq!(lios.set("north", change).await.0, StatusCode::OK);
    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"][0]["status"], "ok");
    assert_eq!(solar["sources"][0]["values"]["power_kw"]["value"], 1.0);

    // A second instance, added in the app, with its own status.
    let change = json!({ "values": { "url": url, "token": "wrong" }, "roles": roles });
    let (status, body) = lios.set("south", change).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("wrong"));
    let connector: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(connector["status"], "not_connected");
    let instances = &connector["instances"];
    assert_eq!(instances[0]["status"], "ok");
    assert_eq!(instances[1]["status"], "not_connected");
    assert_eq!(instances[1]["source"], "app");
    assert_eq!(instances[1]["fields"][1]["source"], "app");
    assert_eq!(instances[1]["fields"][1]["value"], Value::Null);

    for bad in [
        json!({ "roles": { "solar_power": ["not an entity"] } }),
        json!({ "roles": { "solar_power": ["sensor.a", "sensor.b"] } }),
        json!({ "roles": { "no_such_role": ["sensor.a"] } }),
        json!({ "values": { "url": "ftp://x" } }),
    ] {
        assert_eq!(lios.set("north", bad).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(
        lios.set("NORTH", json!({})).await.0,
        StatusCode::BAD_REQUEST
    );

    // A failed read keeps the last values, labelled; a new mapping does not inherit them.
    let change = json!({ "values": { "token": "wrong" } });
    assert_eq!(lios.set("north", change).await.0, StatusCode::OK);
    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"][0]["status"], "not_connected");
    assert_eq!(solar["sources"][0]["values"]["power_kw"]["value"], 1.0);
    lios.map(
        "north",
        json!({ "solar_grid_power": ["sensor.demo_pv_power"] }),
    )
    .await;
    let solar = lios.get("/v1/solar").await;
    assert_eq!(solar["sources"][0]["values"], Value::Null);

    // Removing clears it; switching the connector off hides the rest.
    assert_eq!(lios.set("south", Value::Null).await.0, StatusCode::OK);
    assert_eq!(
        lios.get("/v1/solar").await["sources"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let off = json!({ "enabled": false });
    lios.send("PUT", "/v1/connectors/homeassistant", off).await;
    let solar = lios.get("/v1/solar").await;
    assert_eq!(
        (&solar["enabled"], &solar["sources"]),
        (&json!(false), &json!([]))
    );

    let saved = std::fs::read_to_string(lios.dir.join("settings.json")).unwrap();
    assert!(saved.contains("sensor.demo_pv_power"));
}
