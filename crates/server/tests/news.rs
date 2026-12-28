//! News end to end: invented feeds, a mock model, the real service, store and API.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, FeedDefault, Registry};
use lios_server::news::{NewsService, PER_FEED_CAP};
use lios_server::store::Store;
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";

/// What the model answers next.
#[derive(Clone, Copy, PartialEq)]
enum Model {
    Good,
    Down,
    NotJson,
    NoChoices,
    Prose,
    WrongShape,
    BadVerdicts,
    /// Answers for every item but the first.
    Partial,
}

#[derive(Default)]
struct Mock {
    /// name -> (document, etag)
    feeds: Mutex<HashMap<String, (String, Option<String>)>>,
    /// `If-None-Match` of each feed request.
    conditional: Mutex<Vec<Option<String>>>,
    model: Mutex<Option<Model>>,
    /// Every request body the model got, with its authorization.
    asked: Mutex<Vec<(String, Value)>>,
}

impl Mock {
    fn model(&self, mode: Model) {
        *self.model.lock().unwrap() = Some(mode);
    }

    fn feed(&self, name: &str, document: String, etag: Option<&str>) {
        let etag = etag.map(str::to_string);
        self.feeds
            .lock()
            .unwrap()
            .insert(name.to_string(), (document, etag));
    }

    /// The titles of each model request.
    fn batches(&self) -> Vec<Vec<String>> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| {
                items(body)
                    .iter()
                    .map(|i| i["title"].as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }
}

fn items(body: &Value) -> Vec<Value> {
    let content = body["messages"][1]["content"].as_str().unwrap();
    serde_json::from_str::<Value>(content).unwrap()["items"]
        .as_array()
        .unwrap()
        .clone()
}

async fn serve_feed(
    State(mock): State<Arc<Mock>>,
    UrlPath(name): UrlPath<String>,
    headers: HeaderMap,
) -> Response {
    let sent = headers
        .get("if-none-match")
        .map(|v| v.to_str().unwrap().to_string());
    mock.conditional.lock().unwrap().push(sent.clone());
    let Some((document, etag)) = mock.feeds.lock().unwrap().get(&name).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match etag {
        Some(etag) if sent.as_deref() == Some(etag.as_str()) => {
            StatusCode::NOT_MODIFIED.into_response()
        }
        Some(etag) => ([("etag", etag)], document).into_response(),
        None => document.into_response(),
    }
}

/// Keeps titles containing "keep".
async fn complete(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let auth = headers["authorization"].to_str().unwrap().to_string();
    mock.asked.lock().unwrap().push((auth, body.clone()));
    let mode = mock.model.lock().unwrap().unwrap_or(Model::Good);
    let answer = |content: String| {
        Json(json!({"choices": [{"message": {"content": content}}]})).into_response()
    };
    let verdicts = |skip: usize| {
        let verdicts: Vec<Value> = items(&body)
            .iter()
            .skip(skip)
            .map(|item| {
                let keep = item["title"].as_str().unwrap().contains("keep");
                json!({"id": item["id"], "keep": keep, "score": if keep { 90 } else { 10 },
                       "reason": if keep { "asked for" } else { "not asked for" }})
            })
            .collect();
        answer(json!({ "verdicts": verdicts }).to_string())
    };
    match mode {
        Model::Good => verdicts(0),
        Model::Partial => verdicts(1),
        Model::Down => StatusCode::BAD_GATEWAY.into_response(),
        Model::NotJson => "nope".into_response(),
        Model::NoChoices => Json(json!({"choices": []})).into_response(),
        Model::Prose => answer("I would keep the first one.".to_string()),
        Model::WrongShape => answer(r#"[{"id":1,"keep":true}]"#.to_string()),
        Model::BadVerdicts => answer(
            json!({"verdicts": items(&body).iter().map(|i| json!(
                {"id": i["id"], "keep": "yes", "score": 500, "reason": "x"}
            )).collect::<Vec<_>>()})
            .to_string(),
        ),
    }
}

async fn mock() -> (String, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let app = Router::new()
        .route("/feeds/{name}", get(serve_feed))
        .route("/v1/chat/completions", post(complete))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), mock)
}

/// (guid, title, link path, days ago, description)
type Entry<'a> = (&'a str, &'a str, &'a str, i64, &'a str);

fn rss(entries: &[Entry]) -> String {
    let items: String = entries
        .iter()
        .map(|(guid, title, path, days, text)| {
            let date = (Utc::now() - chrono::Duration::days(*days)).to_rfc2822();
            format!(
                "<item><guid isPermaLink=\"false\">{guid}</guid><title>{title}</title>\
                 <link>https://news.example/{path}</link><pubDate>{date}</pubDate>\
                 <description><![CDATA[{text}]]></description></item>"
            )
        })
        .collect();
    format!("<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>t</title>{items}</channel></rss>")
}

fn atom(entries: &[(&str, &str, &str)]) -> String {
    let entries: String = entries
        .iter()
        .map(|(id, title, path)| {
            format!(
                "<entry><id>{id}</id><title>{title}</title>\
                 <link href=\"https://news.example/{path}\"/>\
                 <updated>2026-03-02T10:00:00Z</updated><summary>s</summary></entry>"
            )
        })
        .collect();
    format!(
        "<feed xmlns=\"http://www.w3.org/2005/Atom\"><title>t</title><id>f</id>{entries}</feed>"
    )
}

struct Lios {
    app: Router,
    news: Arc<NewsService>,
    dir: PathBuf,
}

fn defaults(dir: &std::path::Path, url: &str, key: Option<&str>) -> ConnectorDefaults {
    ConnectorDefaults {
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
        ai_base_url: Some(url.to_string()),
        ai_key: key.map(str::to_string),
        ai_model: None,
        ha_instances: Vec::new(),
        caldav_url: None,
        caldav_username: None,
        caldav_password: None,
        news_prompt: Some("server prompt".to_string()),
        news_feeds: ["alpha", "beta"]
            .iter()
            .map(|name| FeedDefault {
                name: name.to_string(),
                url: format!("{url}/feeds/{name}"),
            })
            .collect(),
        paperless_url: None,
        paperless_token: None,
        paperless_web_url: None,
        documents_prompt: None,
        infra: Default::default(),
    }
}

fn lios(tag: &str, url: &str, key: Option<&str>) -> Lios {
    let dir = std::env::temp_dir().join(format!(
        "lios-news-{tag}-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let registry =
        Arc::new(Registry::load(dir.join("settings.json"), defaults(&dir, url, key)).unwrap());
    let store = Arc::new(Store::open_in_memory().unwrap());
    let news = Arc::new(NewsService::new(
        registry.clone(),
        store.clone(),
        reqwest::Client::new(),
    ));
    let state = AppState::new(store, TOKEN.to_string(), Duration::from_secs(1800), Tz::UTC)
        .with_registry(registry)
        .with_news(news.clone());
    Lios {
        app: router(state),
        news,
        dir,
    }
}

impl Lios {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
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

    async fn news(&self, filter: &str) -> Value {
        let (status, body) = self
            .call("GET", &format!("/v1/news?filter={filter}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    async fn titles(&self, filter: &str) -> Vec<String> {
        self.news(filter).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap().to_string())
            .collect()
    }

    async fn settings(&self, change: Value) -> (StatusCode, Value) {
        self.call("PUT", "/v1/connectors/news", Some(change)).await
    }

    /// Wait until the background ranking has nothing left.
    async fn ranked(&self) -> Value {
        for _ in 0..200 {
            let body = self.news("all").await;
            if body["ai"]["pending"] == 0 {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("ranking did not finish");
    }
}

const OLD: Entry = ("o1", "old keep", "old", 3, "before");

/// Both feeds read once, so that later entries are new.
async fn baselined(tag: &str, key: Option<&str>) -> (Lios, String, Arc<Mock>) {
    let (url, mock) = mock().await;
    mock.feed("alpha", rss(&[OLD]), None);
    mock.feed("beta", atom(&[("b0", "old atom", "b0")]), None);
    let lios = lios(tag, &url, key);
    lios.news.poll().await;
    (lios, url, mock)
}

#[tokio::test]
async fn first_run_baselines_then_lists_new_items_once() {
    let (lios, _, mock) = baselined("baseline", Some("news-key")).await;
    let body = lios.news("all").await;
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["unread_relevant"], 0);
    assert_eq!(body["feeds"][0]["status"], "ok");
    assert!(mock.asked.lock().unwrap().is_empty());

    mock.feed(
        "alpha",
        rss(&[
            OLD,
            ("n1", "keep this", "one", 0, "<p>Some <b>text</b></p>"),
            ("n2", "drop that", "two", 0, "x"),
            // Back-dated but unseen: it is new to the reader.
            ("n3", "keep older", "three", 30, "x"),
            // The same GUID again, and an old article under a new GUID and tracked link.
            ("o1", "old keep renamed", "moved", 0, "x"),
            ("n4", "old keep again", "old?utm_source=a", 0, "x"),
        ]),
        None,
    );
    // The same article in the other feed.
    mock.feed(
        "beta",
        atom(&[
            ("b0", "old atom", "b0"),
            ("b1", "keep this elsewhere", "one#c"),
        ]),
        None,
    );
    lios.news.poll().await;
    lios.news.poll().await;

    assert_eq!(lios.titles("relevant").await, ["keep this", "keep older"]);
    assert_eq!(
        lios.titles("all").await,
        ["keep this", "keep older", "drop that"]
    );
    let body = lios.news("all").await;
    let first = &body["items"][0];
    assert_eq!(first["verdict"], "keep");
    assert_eq!(first["score"], 90);
    assert_eq!(first["reason"], "asked for");
    assert_eq!(first["source"], "alpha");
    assert_eq!(body["unread_relevant"], 2);
    assert_eq!(body["ai"]["status"], "ok");

    // Sent once, with the prompt, a plain snippet and no fallbacks.
    assert_eq!(mock.batches().len(), 1);
    let (auth, request) = mock.asked.lock().unwrap()[0].clone();
    assert_eq!(auth, "Bearer news-key");
    assert_eq!(request["model"], "jarvis");
    assert_eq!(request["temperature"], 0);
    assert_eq!(request["disable_fallbacks"], true);
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("server prompt"));
    let sent = items(&request);
    let one = sent.iter().find(|i| i["title"] == "keep this").unwrap();
    assert_eq!(one["snippet"], "Some text");
    assert_eq!(one.as_object().unwrap().len(), 4);

    // Opening marks it seen.
    let (status, _) = lios
        .call("POST", "/v1/news/seen", Some(json!({"ids": [first["id"]]})))
        .await;
    assert_eq!(status, StatusCode::OK);
    let body = lios.news("relevant").await;
    assert_eq!(body["unread_relevant"], 1);
    assert_eq!(body["items"][0]["seen"], true);
}

#[tokio::test]
async fn conditional_get_caps_and_broken_feeds() {
    let (url, mock) = mock().await;
    mock.feed("alpha", rss(&[OLD]), Some("\"v1\""));
    let lios = lios("conditional", &url, None);
    lios.news.poll().await;
    lios.news.poll().await;
    // The second request for alpha carried the validator and got 304.
    assert!(mock
        .conditional
        .lock()
        .unwrap()
        .contains(&Some("\"v1\"".to_string())));
    let body = lios.news("all").await;
    assert_eq!(body["feeds"][0]["status"], "ok");
    // Beta is missing: said, not silently empty.
    assert_eq!(body["feeds"][1]["status"], "failed");
    assert!(body["feeds"][1]["error"].as_str().unwrap().contains("404"));

    let many: Vec<(String, String)> = (0..PER_FEED_CAP + 5)
        .map(|i| (format!("m{i}"), format!("item {i}")))
        .collect();
    let entries: Vec<Entry> = many
        .iter()
        .map(|(id, title)| (id.as_str(), title.as_str(), id.as_str(), 0, "x"))
        .collect();
    mock.feed("alpha", rss(&entries), Some("\"v2\""));
    mock.feed("beta", "<html>sign in</html>".to_string(), None);
    lios.news.poll().await;
    let body = lios.news("all").await;
    assert_eq!(body["items"].as_array().unwrap().len(), PER_FEED_CAP);
    assert_eq!(body["feeds"][0]["skipped"], 5);
    assert!(body["feeds"][1]["error"]
        .as_str()
        .unwrap()
        .contains("not a readable"));
    // What was left out does not come back.
    mock.feed("alpha", rss(&entries), Some("\"v3\""));
    lios.news.poll().await;
    assert_eq!(
        lios.news("all").await["items"].as_array().unwrap().len(),
        PER_FEED_CAP
    );
}

#[tokio::test]
async fn without_a_model_key_nothing_is_hidden() {
    let (lios, _, mock) = baselined("nokey", None).await;
    mock.feed("alpha", rss(&[OLD, ("n", "drop me", "n", 0, "x")]), None);
    lios.news.poll().await;
    let body = lios.news("relevant").await;
    assert_eq!(body["ai"]["status"], "needs_key");
    assert!(body["ai"]["reason"]
        .as_str()
        .unwrap()
        .contains("needs model key"));
    assert_eq!(body["ai"]["pending"], 1);
    assert_eq!(body["items"][0]["verdict"], Value::Null);
    assert_eq!(body["unread_relevant"], 1);
    assert!(mock.asked.lock().unwrap().is_empty());

    // With a key from the app the waiting item is judged.
    let (status, connector) = lios
        .call(
            "PUT",
            "/v1/models/default",
            Some(json!({"values": {"key": "app-key"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!connector.to_string().contains("app-key"));
    lios.ranked().await;
    assert_eq!(lios.titles("relevant").await, Vec::<String>::new());
    assert_eq!(mock.asked.lock().unwrap()[0].0, "Bearer app-key");
}

#[tokio::test]
async fn a_failed_model_call_leaves_items_unjudged_until_one_works() {
    let (lios, _, mock) = baselined("failures", Some("k")).await;
    mock.feed(
        "alpha",
        rss(&[
            OLD,
            ("a", "keep a", "a", 0, "x"),
            ("b", "drop b", "b", 1, "x"),
        ]),
        None,
    );
    for mode in [
        Model::Down,
        Model::NotJson,
        Model::NoChoices,
        Model::Prose,
        Model::WrongShape,
        Model::BadVerdicts,
    ] {
        mock.model(mode);
        lios.news.poll().await;
        let body = lios.news("relevant").await;
        assert_eq!(body["ai"]["status"], "failing");
        assert_eq!(body["ai"]["pending"], 2);
        assert_eq!(body["items"].as_array().unwrap().len(), 2);
        assert_eq!(body["items"][0]["verdict"], Value::Null);
    }
    // One verdict missing: the other one counts.
    mock.model(Model::Partial);
    lios.news.poll().await;
    assert_eq!(lios.news("all").await["ai"]["pending"], 1);
    mock.model(Model::Good);
    lios.news.poll().await;
    let body = lios.news("all").await;
    assert_eq!(body["ai"]["pending"], 0);
    assert_eq!(body["ai"]["status"], "ok");
    assert_eq!(mock.batches().last().unwrap().len(), 1);
}

#[tokio::test]
async fn items_go_to_the_model_in_batches_of_twenty() {
    let (lios, _, mock) = baselined("batches", Some("k")).await;
    let ids: Vec<String> = (0..25).map(|i| format!("keep {i}")).collect();
    let entries: Vec<Entry> = ids
        .iter()
        .map(|id| (id.as_str(), id.as_str(), id.as_str(), 0, "x"))
        .collect();
    mock.feed("alpha", rss(&entries), None);
    lios.news.poll().await;
    let sizes: Vec<usize> = mock.batches().iter().map(Vec::len).collect();
    assert_eq!(sizes, [20, 5]);
}

#[tokio::test]
async fn a_new_prompt_marks_verdicts_stale_and_reranks_on_request() {
    let (lios, _, mock) = baselined("rerank", Some("k")).await;
    mock.feed("alpha", rss(&[OLD, ("a", "keep a", "a", 0, "x")]), None);
    lios.news.poll().await;
    assert_eq!(mock.batches().len(), 1);

    let (status, connector) = lios
        .settings(json!({"values": {"prompt": "first line\r\nsecond line"}}))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connector["fields"][0]["value"], "first line\nsecond line");
    assert_eq!(connector["fields"][0]["source"], "app");
    lios.news.poll().await;
    let body = lios.news("all").await;
    assert_eq!(body["ai"]["stale"], 1);
    assert_eq!(body["items"][0]["stale"], true);
    // Not asked again by itself.
    assert_eq!(mock.batches().len(), 1);

    // A failing re-rank keeps the old verdict and stays queued.
    mock.model(Model::Down);
    let (status, body) = lios.call("POST", "/v1/news/rerank", None).await;
    assert_eq!((status, &body["queued"]), (StatusCode::OK, &json!(1)));
    lios.news.rank().await;
    let body = lios.news("all").await;
    assert_eq!(body["items"][0]["verdict"], "keep");
    assert_eq!(body["ai"]["pending"], 1);

    mock.model(Model::Good);
    lios.news.rank().await;
    let body = lios.ranked().await;
    assert_eq!(body["ai"]["stale"], 0);
    assert_eq!(body["items"][0]["stale"], false);
    assert!(
        mock.asked.lock().unwrap().last().unwrap().1["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("second line")
    );

    // Removing the app's value brings the server's back.
    let (_, connector) = lios.settings(json!({"values": {"prompt": null}})).await;
    assert_eq!(connector["fields"][0]["source"], "server");
    assert_eq!(connector["fields"][0]["value"], "server prompt");

    // An empty prompt in the app switches the prefilter off.
    let (status, _) = lios.settings(json!({"values": {"prompt": ""}})).await;
    assert_eq!(status, StatusCode::OK);
    let asked = mock.batches().len();
    mock.feed(
        "alpha",
        rss(&[
            OLD,
            ("a", "keep a", "a", 1, "x"),
            ("z", "drop z", "z", 0, "x"),
        ]),
        None,
    );
    lios.news.poll().await;
    let body = lios.news("relevant").await;
    assert_eq!(body["ai"]["status"], "off");
    assert_eq!(body["items"].as_array().unwrap().len(), 2);
    assert_eq!(body["items"][1]["verdict"], Value::Null);
    assert_eq!(mock.batches().len(), asked);
}

#[tokio::test]
async fn feeds_are_changed_in_the_app() {
    let (lios, url, mock) = baselined("feeds", Some("k")).await;
    let alpha = format!("{url}/feeds/alpha");
    let beta = format!("{url}/feeds/beta");
    let gamma = format!("{url}/feeds/gamma");
    mock.feed("gamma", rss(&[("g0", "gamma old", "g0", 0, "x")]), None);

    let (status, connector) = lios
        .settings(json!({"feeds": {
            beta.clone(): null,
            gamma.clone(): {"name": "Gamma", "include": ["Rust", " "], "exclude": ["sponsored"]},
        }}))
        .await;
    assert_eq!(status, StatusCode::OK, "{connector}");
    let names: Vec<&str> = connector["feeds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "Gamma"]);
    assert_eq!(connector["feeds"][1]["include"], json!(["Rust"]));
    // The new feed was read at once, as its baseline.
    assert_eq!(connector["feeds"][1]["status"], "ok");
    assert_eq!(lios.titles("all").await, Vec::<String>::new());

    mock.feed(
        "gamma",
        rss(&[
            ("g1", "keep rust release", "g1", 0, "x"),
            ("g2", "keep cooking", "g2", 0, "x"),
            ("g3", "keep rust offer", "g3", 0, "Sponsored post"),
        ]),
        None,
    );
    lios.news.poll().await;
    assert_eq!(lios.titles("all").await, ["keep rust release"]);

    // Removed: its items leave the list. Added again: a new baseline.
    lios.settings(json!({"feeds": {gamma.clone(): null}})).await;
    assert_eq!(lios.titles("all").await, Vec::<String>::new());
    mock.feed("gamma", rss(&[("g9", "while away", "g9", 0, "x")]), None);
    lios.settings(json!({"feeds": {gamma.clone(): {"name": "Gamma"}}}))
        .await;
    assert_eq!(lios.titles("all").await, ["keep rust release"]);

    // Without a name the host stands in, never the address with its key.
    let (_, connector) = lios
        .settings(json!({"feeds": {format!("{gamma}?key=hidden"): {}}}))
        .await;
    assert_eq!(connector["feeds"][2]["name"], "127.0.0.1");

    // Invalid changes are refused as a whole.
    for bad in [
        json!({"feeds": {"file:///etc/passwd": {}}}),
        json!({"feeds": {"https://user:pw@x.example/f": {}}}),
        json!({"feeds": {alpha.clone(): {"include": vec!["w"; 21]}}}),
    ] {
        assert_eq!(lios.settings(bad).await.0, StatusCode::BAD_REQUEST);
    }
    let (status, _) = lios
        .call(
            "PUT",
            "/v1/connectors/mail",
            Some(json!({"feeds": {alpha: {}}})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Off: nothing is read or listed.
    lios.settings(json!({"enabled": false})).await;
    let before = mock.conditional.lock().unwrap().len();
    lios.news.poll().await;
    assert_eq!(mock.conditional.lock().unwrap().len(), before);
    let body = lios.news("all").await;
    assert_eq!(body["enabled"], false);
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["unread_relevant"], Value::Null);
}

#[tokio::test]
async fn local_models_are_shared_chosen_and_their_keys_write_only() {
    let (url, _mock) = mock().await;
    let lios = lios("models", &url, Some("server-model-key"));
    let (_, body) = lios.call("GET", "/v1/models", None).await;
    assert!(!body.to_string().contains("server-model-key"));
    assert_eq!(body["models"][0]["name"], "default");
    assert_eq!(body["models"][0]["model"], "jarvis");
    assert_eq!(body["models"][0]["key_source"], "server");
    assert_eq!(
        body["models"][0]["used_by"],
        json!(["Mail", "News", "Documents"])
    );

    let (status, body) = lios
        .call(
            "PUT",
            "/v1/models/small",
            Some(json!({"values": {"model": "tiny-local", "key": "small-key"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.to_string().contains("small-key"));
    // An added model does not borrow the server's key.
    lios.call("PUT", "/v1/models/bare", Some(json!({"values": {}})))
        .await;
    let (_, body) = lios.call("GET", "/v1/models", None).await;
    assert_eq!(body["models"][1]["name"], "bare");
    assert_eq!(body["models"][1]["key_source"], "unset");

    let (status, connector) = lios.settings(json!({"values": {"model": "small"}})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(connector["fields"][1]["value"], "small");
    assert_eq!(
        connector["fields"][1]["options"],
        json!(["default", "bare", "small"])
    );
    assert_eq!(lios.news("all").await["ai"]["model"], "tiny-local");
    assert_eq!(
        lios.settings(json!({"values": {"model": "nope"}})).await.0,
        StatusCode::BAD_REQUEST
    );
    // In use, so it stays; an unused one goes.
    let (status, body) = lios.call("DELETE", "/v1/models/small", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("News"));
    let (status, _) = lios.call("DELETE", "/v1/models/bare", None).await;
    assert_eq!(status, StatusCode::OK);

    lios.settings(json!({"values": {"model": null}})).await;
    assert_eq!(lios.news("all").await["ai"]["model"], "jarvis");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::metadata(lios.dir.join("settings.json")).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_model_saved_for_mail_becomes_the_default() {
    let (url, _mock) = mock().await;
    let dir = std::env::temp_dir().join(format!(
        "lios-news-move-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let saved = json!({"mail": {"values": {"ai_model": "old-local", "ai_key": "old-key"}}});
    std::fs::write(dir.join("settings.json"), saved.to_string()).unwrap();
    let registry = Registry::load(dir.join("settings.json"), defaults(&dir, &url, None)).unwrap();
    for id in ["mail", "news"] {
        let model = registry.selected_model(id).unwrap();
        assert_eq!(model.model.0, "old-local");
        assert_eq!(model.key.0.as_deref(), Some("old-key"));
    }
}
