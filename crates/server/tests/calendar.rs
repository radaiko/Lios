//! The calendar end to end: a mock CalDAV server, the real service, store and API.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use chrono::{Days, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::calendar::CalendarService;
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";
const PASSWORD: &str = "app-password-1";

#[derive(Default)]
struct Mock {
    /// ICS bodies of the one event calendar.
    events: Mutex<Vec<String>>,
    broken: Mutex<bool>,
    /// A second calendar that always fails.
    second: Mutex<bool>,
    seen: Mutex<Vec<String>>,
}

fn multistatus(responses: &str) -> Response {
    (
        StatusCode::MULTI_STATUS,
        format!(
            "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" \
             xmlns:c=\"urn:ietf:params:xml:ns:caldav\">{responses}</d:multistatus>"
        ),
    )
        .into_response()
}

fn response(href: &str, props: &str) -> String {
    format!(
        "<d:response><d:href>{href}</d:href><d:propstat><d:prop>{props}</d:prop>\
         <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
    )
}

async fn dav(State(mock): State<Arc<Mock>>, request: Request) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    mock.seen.lock().unwrap().push(format!("{method} {path}"));
    let expected = "Basic cmVhZGVyOmFwcC1wYXNzd29yZC0x"; // reader:app-password-1
    if request.headers().get(header::AUTHORIZATION) != Some(&expected.parse().unwrap()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match (method.as_str(), path.as_str()) {
        ("PROPFIND", "/.well-known/caldav") => {
            (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, "/dav/")]).into_response()
        }
        ("PROPFIND", "/dav/") => multistatus(&response(
            "/dav/",
            "<d:current-user-principal><d:href>/p/</d:href></d:current-user-principal>",
        )),
        ("PROPFIND", "/p/") => multistatus(&response(
            "/p/",
            "<c:calendar-home-set><d:href>/home/</d:href></c:calendar-home-set>",
        )),
        ("PROPFIND", "/home/") => {
            let kind = "<d:resourcetype><d:collection/><c:calendar/></d:resourcetype>";
            let second = if *mock.second.lock().unwrap() {
                response(
                    "/home/odd/",
                    &format!("{kind}<d:displayname>Odd</d:displayname>"),
                )
            } else {
                String::new()
            };
            multistatus(&format!(
                "{second}{}{}{}",
                response("/home/", "<d:resourcetype><d:collection/></d:resourcetype>"),
                response(
                    "/home/work/",
                    &format!("{kind}<d:displayname>Work</d:displayname>")
                ),
                response(
                    "/home/tasks/",
                    &format!(
                        "{kind}<c:supported-calendar-component-set><c:comp name=\"VTODO\"/>\
                         </c:supported-calendar-component-set>"
                    )
                ),
            ))
        }
        ("REPORT", "/home/odd/") => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        ("REPORT", "/home/work/") => {
            if *mock.broken.lock().unwrap() {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let data: String = mock
                .events
                .lock()
                .unwrap()
                .iter()
                .map(|e| {
                    response(
                        "/home/work/x.ics",
                        &format!(
                            "<c:calendar-data>BEGIN:VCALENDAR\n{e}\nEND:VCALENDAR</c:calendar-data>"
                        ),
                    )
                })
                .collect();
            multistatus(&data)
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn mock() -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let app = Router::new().fallback(dav).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), mock)
}

fn today(offset: u64) -> String {
    (Utc::now().date_naive() + Days::new(offset))
        .format("%Y%m%d")
        .to_string()
}

fn vevent(title: &str, day: u64, time: &str) -> String {
    let date = today(day);
    format!("BEGIN:VEVENT\nUID:{title}\nSUMMARY:{title}\nDTSTART:{date}T{time}00Z\nDURATION:PT1H\nEND:VEVENT")
}

struct Lios {
    app: Router,
    calendar: Arc<CalendarService>,
}

fn lios(url: Option<&str>) -> Lios {
    let dir = std::env::temp_dir().join(format!(
        "lios-calendar-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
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
        ha_instances: Vec::new(),
        caldav_url: url.map(str::to_string),
        caldav_username: url.map(|_| "reader".to_string()),
        caldav_password: url.map(|_| PASSWORD.to_string()),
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
    let calendar =
        Arc::new(CalendarService::new(registry.clone(), store.clone(), Tz::UTC).unwrap());
    let state = AppState::new(store, TOKEN.to_string(), Duration::from_secs(1800), Tz::UTC)
        .with_registry(registry)
        .with_calendar(calendar.clone());
    Lios {
        app: router(state),
        calendar,
    }
}

impl Lios {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn view(&self) -> Value {
        self.call("GET", "/v1/calendar?tz=UTC", None).await.1
    }
}

fn titles(view: &Value, day: usize) -> Vec<&str> {
    view["days"][day]["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["title"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn caldav_is_discovered_read_and_keeps_the_last_good_events() {
    let (url, mock) = mock().await;
    let lios = lios(Some(&url));
    let view = lios.view().await;
    assert_eq!(view["days"], Value::Null);
    assert_eq!(view["sources"][1]["status"], "pending");

    *mock.events.lock().unwrap() = vec![
        vevent("Later", 0, "1500"),
        vevent("Early", 0, "0800"),
        vevent("Tomorrow", 1, "0900"),
        vevent("Next week", 6, "0900"),
    ];
    lios.calendar.sync().await;
    let view = lios.view().await;
    assert_eq!(titles(&view, 0), ["Early", "Later"]);
    assert_eq!(titles(&view, 1), ["Tomorrow"]);
    assert_eq!(view["days"][0]["events"][0]["calendar"], "Work");
    assert_eq!(view["sources"][1]["status"], "ok");
    // The task list was not asked, and the well-known redirect was followed.
    let seen = mock.seen.lock().unwrap().join(", ");
    assert!(seen.contains("PROPFIND /.well-known/caldav"));
    assert!(!seen.contains("/home/tasks/"));

    *mock.broken.lock().unwrap() = true;
    lios.calendar.sync().await;
    let view = lios.view().await;
    assert_eq!(view["sources"][1]["status"], "failed");
    assert_eq!(view["complete"], false);
    assert_eq!(titles(&view, 0), ["Early", "Later"]);
}

#[tokio::test]
async fn iphone_uploads_are_merged_with_caldav() {
    let (url, mock) = mock().await;
    let lios = lios(Some(&url));
    *mock.events.lock().unwrap() = vec![vevent("Shared", 0, "1000")];
    lios.calendar.sync().await;

    let date = Utc::now().date_naive();
    let uploaded = |title: &str, hour: u32| {
        json!({"title": title, "calendar": "Home", "all_day": false,
               "start": format!("{date}T{hour:02}:00:00Z"),
               "end": format!("{date}T{:02}:00:00Z", hour + 1)})
    };
    let birthday = json!({"title": "Birthday", "calendar": "Home", "all_day": true,
        "start": date.to_string(), "end": (date + Days::new(1)).to_string()});
    let (status, body) = lios
        .call(
            "POST",
            "/v1/uploads/calendar",
            Some(json!({"events": [uploaded("Shared", 10), uploaded("Phone only", 12), birthday]})),
        )
        .await;
    assert_eq!((status, &body["accepted"]), (StatusCode::OK, &json!(3)));
    let view = lios.view().await;
    assert_eq!(titles(&view, 0), ["Birthday", "Shared", "Phone only"]);
    assert_eq!(
        view["days"][0]["events"][1]["sources"],
        json!(["calendar_iphone", "calendar_caldav"])
    );
    assert_eq!(view["complete"], true);

    // An upload replaces the one before; a broken one changes nothing.
    for (events, expected) in [
        (json!([uploaded("Phone only", 12)]), StatusCode::OK),
        (json!([{"title": "secret plan"}]), StatusCode::BAD_REQUEST),
    ] {
        let (status, body) = lios
            .call(
                "POST",
                "/v1/uploads/calendar",
                Some(json!({"events": events})),
            )
            .await;
        assert_eq!(status, expected);
        assert!(!body.to_string().contains("secret plan"));
    }
    assert_eq!(titles(&lios.view().await, 0), ["Shared", "Phone only"]);

    lios.call(
        "PUT",
        "/v1/connectors/calendar_iphone",
        Some(json!({"enabled": false})),
    )
    .await;
    let (status, _) = lios
        .call("POST", "/v1/uploads/calendar", Some(json!({"events": []})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(titles(&lios.view().await, 0), ["Shared"]);
}

#[tokio::test]
async fn caldav_settings_from_the_app() {
    let (url, mock) = mock().await;
    *mock.events.lock().unwrap() = vec![vevent("Mine", 0, "1000")];
    let lios = lios(None);
    let view = lios.view().await;
    assert_eq!(view["sources"][1]["status"], "not_configured");

    let (status, connector) = lios
        .call(
            "PUT",
            "/v1/connectors/calendar_caldav",
            Some(json!({"values": {"url": url, "username": "reader", "password": PASSWORD}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connector["status"], "ok", "{connector}");
    assert!(!connector.to_string().contains(PASSWORD));

    // A wrong password: the other account's events do not linger.
    let (_, connector) = lios
        .call(
            "PUT",
            "/v1/connectors/calendar_caldav",
            Some(json!({"values": {"password": "wrong"}})),
        )
        .await;
    assert_eq!(connector["status"], "failed");
    assert_eq!(lios.view().await["days"], Value::Null);
}

#[tokio::test]
async fn a_server_password_does_not_follow_a_new_address() {
    let (url, _mock) = mock().await;
    let lios = lios(Some(&url));
    let (status, _) = lios
        .call(
            "PUT",
            "/v1/connectors/calendar_caldav",
            Some(json!({"values": {"url": "http://elsewhere.invalid"}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn one_unreadable_calendar_does_not_hide_the_others() {
    let (url, mock) = mock().await;
    let lios = lios(Some(&url));
    *mock.second.lock().unwrap() = true;
    *mock.events.lock().unwrap() = vec![vevent("Early", 0, "1200")];
    lios.calendar.sync().await;
    let view = lios.view().await;
    assert_eq!(view["days"][0]["events"][0]["title"], "Early");
    assert_eq!(view["complete"], false);
    assert!(view.to_string().contains("could not be read: Odd"));
}
