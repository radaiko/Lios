use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use std::collections::BTreeMap;

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use lios_connectors::ha;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::calendar::CalendarService;
use crate::calendar_api;
use crate::claude_connect::{ClaudeConnectManager, FLOW_TIMEOUT_SECONDS};
use crate::codex_connect::{CodexConnectManager, ConnectStatus};
use crate::connectors::{
    descriptor, Change, Descriptor, FieldKind, ModelChange, Registry, UpdateError, APPLE_HEALTH,
    CALENDAR_CALDAV, CALENDAR_IPHONE, CONNECTORS, DOCUMENTS, HOME_ASSISTANT, INSTANCE_FIELDS,
    LITELLM, MAIL, NEWS,
};
use crate::documents::DocumentService;
use crate::documents_api;
use crate::home::HomeService;
use crate::home_api;
use crate::infra::InfraService;
use crate::infra_api;
use crate::infra_config::{CHECKS, INFRA};
use crate::litellm_pricing::LiteLlmPricing;
use crate::mail::MailService;
use crate::mail_api;
use crate::news::NewsService;
use crate::news_api;
use crate::overview;
use crate::recap;
use crate::store::{SnapshotRow, Store};

pub const PROVIDERS: [&str; 3] = ["openrouter", "claude", "codex"];

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub app_token: Arc<String>,
    pub t3_upload_token: Option<Arc<String>>,
    pub hermes_upload_token: Option<Arc<String>>,
    /// Prices T3 and Hermes usage of LiteLLM aliases; `None` leaves it unpriced.
    pub litellm_pricing: Option<Arc<LiteLlmPricing>>,
    pub stale_after: Duration,
    /// Timezone for server-side day and month boundaries (env LIOS_TZ).
    pub tz: Tz,
    pub http: reqwest::Client,
    pub codex_connect: Option<Arc<CodexConnectManager>>,
    pub codex_connector: Option<Arc<lios_connectors::CodexConnector>>,
    pub claude_connect: Option<Arc<ClaudeConnectManager>>,
    pub claude_connector: Option<Arc<lios_connectors::ClaudeConnector>>,
    pub mail: Option<Arc<MailService>>,
    pub home: Option<Arc<HomeService>>,
    pub news: Option<Arc<NewsService>>,
    pub calendar: Option<Arc<CalendarService>>,
    pub documents: Option<Arc<DocumentService>>,
    pub(crate) infra: Option<Arc<InfraService>>,
    pub registry: Option<Arc<Registry>>,
}

impl AppState {
    pub fn new(store: Arc<Store>, app_token: String, stale_after: Duration, tz: Tz) -> Self {
        Self {
            store,
            app_token: Arc::new(app_token),
            t3_upload_token: None,
            hermes_upload_token: None,
            litellm_pricing: None,
            stale_after,
            tz,
            http: reqwest::Client::new(),
            codex_connect: None,
            codex_connector: None,
            claude_connect: None,
            claude_connector: None,
            mail: None,
            home: None,
            news: None,
            calendar: None,
            documents: None,
            infra: None,
            registry: None,
        }
    }

    pub fn with_hermes_upload_token(mut self, token: Option<String>) -> Self {
        self.hermes_upload_token = token.map(Arc::new);
        self
    }

    pub fn with_t3_upload_token(mut self, token: Option<String>) -> Self {
        self.t3_upload_token = token.map(Arc::new);
        self
    }

    pub fn with_litellm_pricing(mut self, pricing: Option<LiteLlmPricing>) -> Self {
        self.litellm_pricing = pricing.map(Arc::new);
        self
    }

    pub fn with_codex_connect(
        mut self,
        manager: Arc<CodexConnectManager>,
        http: reqwest::Client,
    ) -> Self {
        self.codex_connect = Some(manager);
        self.http = http;
        self
    }

    pub fn with_claude(
        mut self,
        manager: Arc<ClaudeConnectManager>,
        connector: Arc<lios_connectors::ClaudeConnector>,
    ) -> Self {
        self.claude_connect = Some(manager);
        self.claude_connector = Some(connector);
        self
    }

    pub fn with_mail(mut self, mail: Arc<MailService>) -> Self {
        self.mail = Some(mail);
        self
    }

    pub fn with_home(mut self, home: Arc<HomeService>) -> Self {
        self.home = Some(home);
        self
    }

    pub fn with_news(mut self, news: Arc<NewsService>) -> Self {
        self.news = Some(news);
        self
    }

    pub fn with_calendar(mut self, calendar: Arc<CalendarService>) -> Self {
        self.calendar = Some(calendar);
        self
    }

    pub fn with_infra(mut self, infra: Arc<InfraService>) -> Self {
        self.infra = Some(infra);
        self
    }

    pub fn with_documents(mut self, documents: Arc<DocumentService>) -> Self {
        self.documents = Some(documents);
        self
    }

    pub fn with_registry(mut self, registry: Arc<Registry>) -> Self {
        self.registry = Some(registry);
        self
    }

    pub(crate) fn is_enabled(&self, id: &str) -> bool {
        self.registry.as_ref().is_none_or(|r| r.is_enabled(id))
    }

    pub fn with_codex_connector(mut self, connector: Arc<lios_connectors::CodexConnector>) -> Self {
        self.codex_connector = Some(connector);
        self
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/ai-usage/latest", get(latest))
        .route("/v1/ai-usage/history", get(history))
        .route("/v1/codex/connect", post(codex_connect_start))
        .route("/v1/codex/connect/{flow_id}", get(codex_connect_poll))
        .route("/v1/claude/connect", post(claude_connect_start))
        .route(
            "/v1/claude/connect/{flow_id}/code",
            post(claude_connect_code),
        )
        .route("/v1/uploads/{kind}", post(upload))
        .route("/v1/health/latest", get(health_latest))
        .route(
            "/v1/t3-usage",
            get(crate::t3_usage_api::get)
                .post(crate::t3_usage_api::upload)
                .layer(DefaultBodyLimit::max(
                    crate::t3_usage::MAX_UPLOAD_BODY_BYTES,
                )),
        )
        .route(
            "/v1/hermes-usage",
            get(crate::hermes_usage_api::get)
                .post(crate::hermes_usage_api::upload)
                .layer(DefaultBodyLimit::max(
                    crate::hermes_usage::MAX_UPLOAD_BODY_BYTES,
                )),
        )
        .route("/v1/car", get(home_api::car))
        .route("/v1/solar", get(home_api::solar))
        .route("/v1/mail", get(mail_api::get_mail))
        .route("/v1/mail/opened", post(mail_api::opened))
        .route("/v1/mail/read", post(mail_api::mark_read))
        .route("/v1/mail/action", post(mail_api::act))
        .route("/v1/mail/bucket", post(mail_api::correct_bucket))
        .route("/v1/calendar", get(calendar_api::get_calendar))
        .route("/v1/news", get(news_api::get_news))
        .route("/v1/news/seen", post(news_api::mark_seen))
        .route("/v1/news/rerank", post(news_api::rerank))
        .route("/v1/infrastructure", get(infra_api::get_infrastructure))
        .route("/v1/documents", get(documents_api::get_documents))
        .route("/v1/documents/seen", post(documents_api::mark_seen))
        .route("/v1/recap", get(recap::get_recap))
        .route("/v1/models", get(models_list))
        .route("/v1/models/{name}", put(model_update).delete(model_remove))
        .route("/v1/connectors", get(connectors_list))
        .route("/v1/connectors/{id}", put(connector_update))
        .route("/v1/connectors/{id}/disconnect", post(connector_disconnect))
        .with_state(state)
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn codex_connect_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(manager) = &state.codex_connect else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Codex connect is not available" })),
        )
            .into_response();
    };
    match manager.start(&state.http, Utc::now()).await {
        Ok(start) => Json(json!({
            "flow_id": start.flow_id,
            "verification_url": start.verification_url,
            "user_code": start.user_code,
            "interval_seconds": start.interval_seconds,
            "expires_in_seconds": start.expires_in_seconds,
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.message }))).into_response(),
    }
}

async fn codex_connect_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(flow_id): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(manager) = &state.codex_connect else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "Codex connect is not available" })),
        )
            .into_response();
    };
    match manager.poll(&state.http, &flow_id, Utc::now()).await {
        ConnectStatus::Pending {
            verification_url,
            user_code,
            interval_seconds,
        } => Json(json!({
            "status": "pending",
            "verification_url": verification_url,
            "user_code": user_code,
            "interval_seconds": interval_seconds,
        }))
        .into_response(),
        ConnectStatus::Connected => {
            // Store a fresh Codex snapshot before reporting success, so the app's
            // reload right after the login does not still see "not connected".
            if state.registry.is_some() {
                refresh(&state, "codex").await;
            } else if let Some(connector) = &state.codex_connector {
                crate::scheduler::run_connector(
                    &state.store,
                    connector.as_ref(),
                    &state.http,
                    Utc::now(),
                )
                .await;
            }
            Json(json!({ "status": "connected" })).into_response()
        }
        ConnectStatus::Expired => Json(json!({ "status": "expired" })).into_response(),
        ConnectStatus::Failed(error) => {
            Json(json!({ "status": "failed", "error": error })).into_response()
        }
        ConnectStatus::Unknown => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown flow" })),
        )
            .into_response(),
    }
}

const MAX_CLAUDE_CODE_LEN: usize = 2048;

fn claude_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "Claude connect is not available" })),
    )
        .into_response()
}

async fn claude_connect_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(manager) = &state.claude_connect else {
        return claude_unavailable();
    };
    match manager.start().await {
        Ok((flow_id, url)) => Json(json!({
            "flow_id": flow_id,
            "verification_url": url,
            "expires_in_seconds": FLOW_TIMEOUT_SECONDS,
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.message }))).into_response(),
    }
}

#[derive(Deserialize)]
struct ClaudeCodeBody {
    code: String,
}

async fn claude_connect_code(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(flow_id): Path<String>,
    Json(body): Json<ClaudeCodeBody>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(manager) = &state.claude_connect else {
        return claude_unavailable();
    };
    let code = body.code.trim();
    if code.is_empty() || code.len() > MAX_CLAUDE_CODE_LEN || code.chars().any(char::is_control) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "code must be a single non-empty line" })),
        )
            .into_response();
    }
    match manager.submit(&flow_id, code).await {
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "unknown flow" })),
        )
            .into_response(),
        Some(Err(e)) => Json(json!({ "status": "failed", "error": e.message })).into_response(),
        Some(Ok(())) => {
            // Store a fresh snapshot first, so the app's reload shows the new values.
            if let Some(connector) = state
                .claude_connector
                .as_ref()
                .filter(|_| state.is_enabled("claude"))
            {
                crate::scheduler::run_connector(
                    &state.store,
                    connector.as_ref(),
                    &state.http,
                    Utc::now(),
                )
                .await;
            }
            Json(json!({ "status": "connected" })).into_response()
        }
    }
}

async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(kind): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    if kind == "calendar" {
        return calendar_api::upload(&state, &body);
    }
    if kind != crate::health::HEALTH_KIND {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown upload kind: {kind}") })),
        )
            .into_response();
    }
    // Refused, so the phone keeps its sync position and sends these once it is on again.
    if !state.is_enabled(APPLE_HEALTH) {
        return error_response(StatusCode::CONFLICT, "Apple Health is turned off");
    }
    let upload = match crate::health::validate_upload(&kind, &body) {
        Ok(items) => items,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
        }
    };
    let now = Utc::now();
    match state.store.apply_health_upload(
        &kind,
        &upload.measurements,
        &upload.deleted_ids,
        upload.replace.as_ref(),
        now,
    ) {
        Ok(deleted) => Json(json!({
            "accepted": upload.measurements.len(),
            "deleted": deleted,
            "last_uploaded_at": now.to_rfc3339(),
        }))
        .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct HealthQuery {
    /// The phone's timezone: days, nights and hours are the person's, not the server's.
    tz: Option<String>,
}

async fn health_latest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HealthQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let tz = query.tz.and_then(|t| t.parse().ok()).unwrap_or(state.tz);
    match crate::health::build_latest(&state.store, Utc::now(), state.stale_after, tz) {
        Ok(mut body) => {
            if !state.is_enabled(APPLE_HEALTH) {
                // The stored measurements stay; they are just not shown.
                body["status"] = json!("disabled");
                body["latest"] = Value::Null;
                body["changes"] = Value::Null;
                body["trend"] = json!([]);
                for key in ["weight_trend", "sleep", "steps", "headline"] {
                    body[key] = Value::Null;
                }
            }
            Json(body).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

/// Fetch one connector now, so a change shows up without waiting for the scheduler.
async fn refresh(state: &AppState, id: &str) {
    if let Some(connector) = state.registry.as_ref().and_then(|r| r.build(id)) {
        crate::scheduler::run_connector(&state.store, connector.as_ref(), &state.http, Utc::now())
            .await;
    }
}

fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// The registry and the named connector, for an authorized request.
fn settings_target(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(Arc<Registry>, &'static Descriptor), Response> {
    authorize(state, headers)?;
    let registry = state.registry.clone().ok_or_else(|| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "connector settings are not available",
        )
    })?;
    let connector =
        descriptor(id).ok_or_else(|| error_response(StatusCode::NOT_FOUND, "unknown connector"))?;
    Ok((registry, connector))
}

/// One connector as the app sees it. Secret values are never included.
async fn connector_json(
    state: &AppState,
    registry: &Registry,
    connector: &Descriptor,
) -> Result<Value, rusqlite::Error> {
    let enabled = registry.is_enabled(connector.id);
    let (status, error) = if !enabled {
        (json!("disabled"), Value::Null)
    } else if connector.id == APPLE_HEALTH {
        let health =
            crate::health::build_latest(&state.store, Utc::now(), state.stale_after, state.tz)?;
        (health["status"].clone(), Value::Null)
    } else if connector.id == LITELLM {
        litellm_status(state, registry)?
    } else if connector.id == MAIL {
        mail_status(state, registry)?
    } else if connector.id == HOME_ASSISTANT {
        home_status(state, registry)?
    } else if connector.id == NEWS {
        news_status(state, registry)?
    } else if connector.id == DOCUMENTS {
        let (status, reason) = documents_api::source_status(
            &registry.documents(),
            &state.store.document_sync()?,
            state.stale_after,
            Utc::now(),
        );
        (json!(status), json!(reason))
    } else if connector.id == CALENDAR_IPHONE || connector.id == CALENDAR_CALDAV {
        let (status, reason, _) =
            calendar_api::source_status(state, connector.id, state.stale_after, Utc::now())?;
        (json!(status), json!(reason))
    } else if INFRA.contains(&connector.id) {
        let source = infra_api::source_state(state, registry, connector.id, Utc::now())?;
        (json!(source.status), json!(source.error))
    } else {
        let source = build_source(state, connector.id, Utc::now())?;
        (source["status"].clone(), source["error"].clone())
    };
    let logged_in = match connector.id {
        "claude" => registry.defaults().claude.cli().logged_in().await,
        "codex" => Some(registry.defaults().codex_store.has_tokens()),
        _ => None,
    };
    let fields: Vec<Value> = connector
        .fields
        .iter()
        .map(|field| {
            let (mut value, source) = registry.value(connector.id, field.key);
            let options: Option<Vec<String>> = (field.kind == FieldKind::Model).then(|| {
                value = Some(registry.model_choice(connector.id));
                registry.models().into_iter().map(|m| m.name).collect()
            });
            json!({
                "options": options,
                "key": field.key,
                "label": field.label,
                "kind": field.kind.as_str(),
                "source": source.as_str(),
                "value": value.filter(|_| field.kind != FieldKind::Secret),
            })
        })
        .collect();
    let accounts = (connector.id == MAIL)
        .then(|| mail_accounts_json(state, registry))
        .transpose()?;
    let feeds = (connector.id == NEWS)
        .then(|| {
            registry
                .news_feeds()
                .iter()
                .map(|feed| news_api::feed_json(state, feed, Utc::now()))
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(json!({
        "feeds": feeds,
        // Why the model is not running, if it should.
        "notice": ai_notice(state, connector.id).filter(|_| enabled),
        "accounts": accounts,
        "instances": match connector.id {
            HOME_ASSISTANT => Some(instances_json(state, registry)?),
            CHECKS => Some(infra_api::checks_json(state, registry)?),
            _ => None,
        },
        "id": connector.id,
        "name": connector.name,
        "group": connector.group,
        "login": connector.login,
        "enabled": enabled,
        "status": status,
        "error": error,
        "logged_in": logged_in,
        "fields": fields,
    }))
}

/// What is wrong with the local model of News or Documents. A prompt left empty on
/// purpose is not a problem.
fn ai_notice(state: &AppState, id: &str) -> Option<String> {
    let (status, reason) = match id {
        NEWS => state.news.as_ref()?.ai_status(),
        DOCUMENTS => state.documents.as_ref()?.ai_status(),
        _ => return None,
    };
    reason.filter(|_| status != "off")
}

/// News is as good as its worst feed. The prefilter is reported apart, as `notice`.
fn news_status(state: &AppState, registry: &Registry) -> Result<(Value, Value), rusqlite::Error> {
    let feeds = registry.news_feeds();
    if feeds.is_empty() {
        return Ok((json!("not_configured"), json!("no feed is set up")));
    }
    for feed in &feeds {
        let value = news_api::feed_json(state, feed, Utc::now())?;
        if value["status"] != "ok" {
            return Ok((
                value["status"].clone(),
                json!(format!(
                    "{}: {}",
                    feed.name,
                    value["error"].as_str().unwrap_or_default()
                )),
            ));
        }
    }
    Ok((json!("ok"), Value::Null))
}

/// Each Home Assistant instance with its own status, settings and role mapping. The
/// token is never included.
fn instances_json(state: &AppState, registry: &Registry) -> Result<Vec<Value>, rusqlite::Error> {
    registry
        .instances()
        .into_iter()
        .map(|instance| {
            let (status, error) = if !instance.enabled {
                ("disabled", None)
            } else if instance.endpoint().is_none() {
                (
                    "not_connected",
                    Some("the URL or token is not set".to_string()),
                )
            } else {
                home_api::instance_status(state, &instance.name, Utc::now())?
            };
            let fields: Vec<Value> = INSTANCE_FIELDS
                .iter()
                .map(|field| {
                    let (value, source) = match field.key {
                        "url" => &instance.url,
                        _ => &instance.token,
                    };
                    json!({
                        "key": field.key,
                        "label": field.label,
                        "kind": field.kind.as_str(),
                        "source": source.as_str(),
                        "value": value.as_ref().filter(|_| field.kind != FieldKind::Secret),
                    })
                })
                .collect();
            let roles: Vec<Value> = ha::ROLES
                .iter()
                .map(|role| {
                    json!({
                        "key": role.key,
                        "label": role.label,
                        "section": role.section.as_str(),
                        "multiple": role.multiple,
                        "entities": instance.roles.get(role.key).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            Ok(json!({
                "name": instance.name,
                "enabled": instance.enabled,
                "source": instance.source.as_str(),
                "status": status,
                "error": error,
                "fields": fields,
                "roles": roles,
            }))
        })
        .collect()
}

/// Home Assistant is as good as its worst instance that is switched on.
fn home_status(state: &AppState, registry: &Registry) -> Result<(Value, Value), rusqlite::Error> {
    let instances = instances_json(state, registry)?;
    let mut active = instances.iter().filter(|i| i["enabled"] == true).peekable();
    if active.peek().is_none() {
        return Ok((json!("not_connected"), json!("no instance is set up")));
    }
    Ok(match active.find(|i| i["status"] != "ok") {
        Some(instance) => (
            instance["status"].clone(),
            json!(format!(
                "{}: {}",
                instance["name"].as_str().unwrap_or_default(),
                instance["error"].as_str().unwrap_or("not read yet")
            )),
        ),
        None => (json!("ok"), Value::Null),
    })
}

/// Each configured mail account; `status` is what the last sync found.
fn mail_accounts_json(
    state: &AppState,
    registry: &Registry,
) -> Result<Vec<Value>, rusqlite::Error> {
    let settings = registry.mail();
    registry
        .mail_accounts()
        .into_iter()
        .map(|account| {
            let (status, error) = if !account.enabled {
                ("disabled", None)
            } else if settings.endpoint.is_none() {
                (
                    "not_connected",
                    Some("the mail server URL or token is not set".to_string()),
                )
            } else {
                let sync = state.store.mail_sync(&account.name)?;
                let (status, _, reason) =
                    mail_api::account_status(&sync, state.stale_after, Utc::now());
                (status, reason)
            };
            Ok(json!({
                "name": account.name,
                "enabled": account.enabled,
                "source": account.source.as_str(),
                "status": status,
                "error": error,
            }))
        })
        .collect()
}

/// Mail is as good as its worst account that is switched on.
fn mail_status(state: &AppState, registry: &Registry) -> Result<(Value, Value), rusqlite::Error> {
    if registry.mail().endpoint.is_none() {
        return Ok((json!("not_connected"), json!("URL and token are needed")));
    }
    let accounts = mail_accounts_json(state, registry)?;
    let mut active = accounts.iter().filter(|a| a["enabled"] == true).peekable();
    if active.peek().is_none() {
        return Ok((json!("not_connected"), json!("no account is switched on")));
    }
    Ok(match active.find(|a| a["status"] != "ok") {
        Some(account) => (
            account["status"].clone(),
            json!(format!(
                "{}: {}",
                account["name"].as_str().unwrap_or_default(),
                account["error"].as_str().unwrap_or_default()
            )),
        ),
        None => (json!("ok"), Value::Null),
    })
}

/// LiteLLM has no snapshots of its own: a problem shows up in the latest Codex one.
fn litellm_status(
    state: &AppState,
    registry: &Registry,
) -> Result<(Value, Value), rusqlite::Error> {
    if registry.litellm().is_none() {
        return Ok((json!("not_connected"), json!("URL and API key are needed")));
    }
    let problem = state
        .store
        .latest_attempt("codex")?
        .and_then(|row| row.values)
        .and_then(|values| {
            values
                .details
                .into_iter()
                .find(|line| line.starts_with("Traffic counts unavailable"))
        });
    Ok(match problem {
        Some(problem) => (json!("failed"), json!(problem)),
        None => (json!("configured"), Value::Null),
    })
}

async fn connector_response(
    state: &AppState,
    registry: &Registry,
    connector: &Descriptor,
) -> Response {
    match connector_json(state, registry, connector).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("store error: {e}"),
        ),
    }
}

fn models_json(registry: &Registry) -> Value {
    let models: Vec<Value> = registry
        .models()
        .into_iter()
        .map(|m| {
            json!({
                "name": m.name,
                "model": m.model.0,
                "model_source": m.model.1.as_str(),
                // The key itself is never returned.
                "key_source": m.key.1.as_str(),
                "used_by": registry.model_users(&m.name),
            })
        })
        .collect();
    json!({ "models": models })
}

fn registry_of(state: &AppState, headers: &HeaderMap) -> Result<Arc<Registry>, Response> {
    authorize(state, headers)?;
    state.registry.clone().ok_or_else(|| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "connector settings are not available",
        )
    })
}

async fn models_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match registry_of(&state, &headers) {
        Ok(registry) => Json(models_json(&registry)).into_response(),
        Err(response) => response,
    }
}

/// Save a change and let the connectors that use a model try again with it.
async fn change_model(
    state: &AppState,
    registry: &Registry,
    name: &str,
    change: Option<ModelChange>,
) -> Response {
    match registry.update_model(name, change) {
        Ok(()) => {}
        Err(e) => return update_error(e),
    }
    let mail = async {
        if let Some(mail) = &state.mail {
            mail.clone().recheck().await;
        }
    };
    let news = async {
        if let Some(news) = &state.news {
            news.clone().recheck().await;
        }
    };
    let documents = async {
        if let Some(documents) = &state.documents {
            documents.clone().recheck().await;
        }
    };
    tokio::join!(mail, news, documents);
    Json(models_json(registry)).into_response()
}

async fn model_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: String,
) -> Response {
    let registry = match registry_of(&state, &headers) {
        Ok(registry) => registry,
        Err(response) => return response,
    };
    // Parsed by hand: the default rejection message can quote a submitted secret.
    let Ok(change) = serde_json::from_str::<ModelChange>(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid settings request");
    };
    change_model(&state, &registry, &name, Some(change)).await
}

async fn model_remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    match registry_of(&state, &headers) {
        Ok(registry) => change_model(&state, &registry, &name, None).await,
        Err(response) => response,
    }
}

fn update_error(e: UpdateError) -> Response {
    match e {
        UpdateError::Invalid(message) => error_response(StatusCode::BAD_REQUEST, message),
        UpdateError::Save(e) => {
            tracing::warn!(error = %e, "failed to save connector settings");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the settings could not be saved",
            )
        }
    }
}

async fn connectors_list(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(registry) = &state.registry else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "connector settings are not available",
        );
    };
    let mut connectors = Vec::new();
    for connector in &CONNECTORS {
        match connector_json(&state, registry, connector).await {
            Ok(body) => connectors.push(body),
            Err(e) => {
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("store error: {e}"),
                )
            }
        }
    }
    Json(json!({ "connectors": connectors })).into_response()
}

async fn connector_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: String,
) -> Response {
    let (registry, connector) = match settings_target(&state, &headers, &id) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    // Parsed by hand: the default rejection message can quote a submitted secret.
    let Ok(change) = serde_json::from_str::<Change>(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid settings request");
    };
    let changes_values = !change.values.is_empty();
    if let Err(e) = registry.update(connector, change) {
        return update_error(e);
    }
    let fetched_with = if connector.id == LITELLM {
        "codex"
    } else {
        connector.id
    };
    if connector.id == MAIL {
        if let Some(mail) = &state.mail {
            mail.clone().recheck().await;
        }
    } else if connector.id == HOME_ASSISTANT {
        if let Some(home) = &state.home {
            home.clone().recheck().await;
        }
    } else if connector.id == CALENDAR_CALDAV {
        // What another account delivered must not stay.
        if changes_values {
            if let Err(e) = state.store.forget_calendar(CALENDAR_CALDAV) {
                tracing::warn!(error = %e, "failed to drop the stored calendar");
            }
        }
        if let Some(calendar) = &state.calendar {
            calendar.clone().recheck().await;
        }
    } else if connector.id == CALENDAR_IPHONE {
        // Nothing to fetch: the app sends it.
    } else if connector.id == NEWS {
        if let Some(news) = &state.news {
            news.clone().recheck().await;
        }
    } else if connector.id == DOCUMENTS {
        if let Some(documents) = &state.documents {
            documents.clone().recheck().await;
        }
    } else if let Some(id) = INFRA.iter().find(|id| **id == connector.id) {
        if let Some(infra) = &state.infra {
            infra.clone().recheck(id).await;
        }
    } else {
        refresh(&state, fetched_with).await;
    }
    connector_response(&state, &registry, connector).await
}

async fn connector_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (registry, connector) = match settings_target(&state, &headers, &id) {
        Ok(target) => target,
        Err(resp) => return resp,
    };
    match connector.id {
        "claude" => {
            if let Err(e) = registry.defaults().claude.cli().logout().await {
                return error_response(StatusCode::BAD_GATEWAY, e.message);
            }
        }
        "codex" => registry.defaults().codex_store.clear_tokens().await,
        _ => {
            return error_response(StatusCode::BAD_REQUEST, "this connector has no login");
        }
    }
    refresh(&state, connector.id).await;
    connector_response(&state, &registry, connector).await
}

/// Constant-time comparison of the presented bearer token with the configured one.
pub(crate) fn token_matches(presented: &str, expected: &str) -> bool {
    let a = presented.as_bytes();
    let b = expected.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u8;
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0 && !expected.is_empty()
}

pub(crate) fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match presented {
        Some(token) if token_matches(token, &state.app_token) => Ok(()),
        _ => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()),
    }
}

async fn latest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let now = Utc::now();
    match build_latest(&state, now) {
        Ok(body) => Json(body).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}

pub fn build_latest(state: &AppState, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let mut sources = Vec::new();
    for provider in PROVIDERS {
        // A connector turned off in the app is not a data source; its history stays.
        if !state.is_enabled(provider) {
            continue;
        }
        sources.push(build_source(state, provider, now)?);
    }
    let overview = build_overview(state, &sources, now)?;
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "stale_after_seconds": state.stale_after.as_secs(),
        "overview": overview,
        "sources": sources,
    }))
}

/// Claude and Codex together, from the values the sources show.
fn build_overview(
    state: &AppState,
    sources: &[Value],
    now: DateTime<Utc>,
) -> Result<overview::Overview, rusqlite::Error> {
    let mut providers = Vec::new();
    for source in sources {
        let Some(name @ ("claude" | "codex")) = source["provider"].as_str() else {
            continue;
        };
        // A login that is gone leaves old values behind; they are not compared.
        let latest = state.store.latest_attempt(name)?;
        if latest.is_some_and(|row| row.outcome == "not_connected") {
            continue;
        }
        let Some(row) = state.store.last_ok(name)? else {
            continue;
        };
        // No values on the source means they must not be shown.
        let Some(values) = row.values.filter(|_| !source["values"].is_null()) else {
            continue;
        };
        providers.push(overview::provider(
            &state.store,
            name,
            &values,
            row.fetched_at,
            source["status"] == "ok",
            now,
        )?);
    }
    let recommendation = overview::recommend(&providers);
    Ok(overview::Overview {
        providers,
        recommendation,
    })
}

fn build_source(
    state: &AppState,
    provider: &str,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let latest = state.store.latest_attempt(provider)?;
    let last_ok = state.store.last_ok(provider)?;

    let Some(latest_row) = latest else {
        return Ok(json!({
            "provider": provider,
            "status": "pending",
            "fetched_at": Value::Null,
            "last_attempt_at": Value::Null,
            "error": Value::Null,
            "values": Value::Null,
            "derived": Value::Null,
        }));
    };

    match latest_row.outcome.as_str() {
        "ok" => {
            let age = now.signed_duration_since(latest_row.fetched_at);
            let stale = age.to_std().map(|d| d > state.stale_after).unwrap_or(false);
            let values = latest_row.values.clone();
            let derived = derived_for(state, provider, &values, now)?;
            Ok(source_json(
                provider,
                if stale { "stale" } else { "ok" },
                Some(latest_row.fetched_at),
                Some(latest_row.fetched_at),
                latest_row.error.as_deref(),
                values,
                derived,
            ))
        }
        "not_connected" => {
            // Keep any last good values so they age under the normal stale rules instead
            // of vanishing; a fresh last good stays "not_connected", an old one is "stale".
            let good: Option<SnapshotRow> = last_ok;
            let fetched_at = good.as_ref().map(|r| r.fetched_at);
            let values = good.and_then(|r| r.values);
            let status = match (fetched_at, &values) {
                (Some(at), Some(_)) => {
                    let age = now.signed_duration_since(at);
                    if age.to_std().map(|d| d > state.stale_after).unwrap_or(false) {
                        "stale"
                    } else {
                        "not_connected"
                    }
                }
                _ => "not_connected",
            };
            let derived = derived_for(state, provider, &values, now)?;
            Ok(source_json(
                provider,
                status,
                fetched_at,
                Some(latest_row.fetched_at),
                latest_row.error.as_deref(),
                values,
                derived,
            ))
        }
        _ => {
            // Failed attempt: keep the last good values available, labelled failed.
            let good: Option<SnapshotRow> = last_ok;
            let fetched_at = good.as_ref().map(|r| r.fetched_at);
            let values = good.and_then(|r| r.values);
            let derived = derived_for(state, provider, &values, now)?;
            Ok(source_json(
                provider,
                "failed",
                fetched_at,
                Some(latest_row.fetched_at),
                latest_row.error.as_deref(),
                values,
                derived,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn source_json(
    provider: &str,
    status: &str,
    fetched_at: Option<DateTime<Utc>>,
    last_attempt_at: Option<DateTime<Utc>>,
    error: Option<&str>,
    values: Option<lios_connector_sdk::ProviderValues>,
    derived: Option<Value>,
) -> Value {
    json!({
        "provider": provider,
        "status": status,
        "fetched_at": fetched_at.map(|t| t.to_rfc3339()),
        "last_attempt_at": last_attempt_at.map(|t| t.to_rfc3339()),
        "error": error,
        "values": values,
        "derived": derived,
    })
}

/// Start of the local day containing `now`, expressed in UTC.
pub(crate) fn start_of_day(now: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let local = now.with_timezone(&tz);
    let naive = local
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time");
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or(now)
}

/// Server-derived fields per provider.
///
/// OpenRouter: account spend today = difference of `total_usage` between snapshots,
/// using the configured `LIOS_TZ` day boundary (default UTC); `None` (JSON null) when
/// there are not two snapshots to compare, so the app never shows a fabricated zero.
/// Request counts for the last 7 completed UTC days and the current UTC month are read
/// from the stored per-day series (activity endpoint days are UTC and exclude today).
/// When the management key is missing or rejected both are null with
/// `needs_management_key: true`, never 0.
///
/// Codex: per-day request/token series merged across snapshots (the latest reading of
/// each date wins; snapshot rows themselves stay append-only), plus today and the last
/// 7 days using the configured timezone. LiteLLM's own dates are UTC.
fn derived_for(
    state: &AppState,
    provider: &str,
    values: &Option<lios_connector_sdk::ProviderValues>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, rusqlite::Error> {
    match provider {
        "openrouter" => derived_openrouter(state, values, now),
        "codex" => derived_codex(state, now),
        _ => Ok(None),
    }
}

/// Average account spend per day over the last two weeks of snapshots; `None` with less
/// than a day of history or nothing spent.
fn spend_per_day(state: &AppState, now: DateTime<Utc>) -> Result<Option<f64>, rusqlite::Error> {
    let since = now - chrono::Duration::days(14);
    let points = state.store.usage_points("openrouter")?;
    let mut recent = points.iter().filter(|(at, _)| *at >= since);
    let (Some(first), Some(last)) = (recent.next(), recent.next_back()) else {
        return Ok(None);
    };
    let days = (last.0 - first.0).num_seconds() as f64 / 86_400.0;
    let spent = last.1 - first.1;
    Ok((days >= 1.0 && spent > 0.0).then_some(spent / days))
}

fn derived_openrouter(
    state: &AppState,
    values: &Option<lios_connector_sdk::ProviderValues>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, rusqlite::Error> {
    let Some(values) = values else {
        return Ok(None);
    };

    let account_today = match (values.total_usage, state.store.last_ok("openrouter")?) {
        (Some(latest_total), Some(latest_row)) => {
            let points = state.store.usage_points("openrouter")?;
            spend_since(
                &points,
                latest_row.fetched_at,
                latest_total,
                start_of_day(now, state.tz),
            )
        }
        _ => Value::Null,
    };

    let mut requests_week = Value::Null;
    let mut requests_month = Value::Null;
    if !values.needs_management_key {
        if let Some((covered_from, covered_to)) = state.store.daily_coverage("openrouter")? {
            // Activity days are UTC and cover completed days only (today is never in it).
            let today = now.date_naive();
            let yesterday = today - chrono::Duration::days(1);
            let to_text = yesterday.format("%Y-%m-%d").to_string();

            let week_from_date = today - chrono::Duration::days(7);
            let week_from = week_from_date.format("%Y-%m-%d").to_string();
            if covered_to.as_str() >= to_text.as_str() {
                let (week_requests, _) =
                    state.store.daily_sum("openrouter", &week_from, &to_text)?;
                requests_week = json!({
                    "from": week_from,
                    "to": to_text,
                    "requests": week_requests,
                });
            }

            let month_from_date =
                NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
            let month_from = month_from_date.format("%Y-%m-%d").to_string();
            if month_from_date <= yesterday {
                let (month_requests, _) =
                    state.store.daily_sum("openrouter", &month_from, &to_text)?;
                let complete = covered_from.as_str() <= month_from.as_str()
                    && covered_to.as_str() >= to_text.as_str();
                requests_month = json!({
                    "from": month_from,
                    "to": to_text,
                    "requests": month_requests,
                    "complete": complete,
                });
            } else {
                // The 1st of a month: no completed day of this month exists yet.
                requests_month = json!({
                    "from": month_from,
                    "to": month_from,
                    "requests": 0,
                    "complete": true,
                });
            }
        }
    }

    Ok(Some(json!({
        "spend_per_day": spend_per_day(state, now)?,
        "account_spend_today": account_today,
        "needs_management_key": values.needs_management_key,
        "requests_week": requests_week,
        "requests_month": requests_month,
    })))
}

const CODEX_MERGE_SNAPSHOTS: u32 = 5000;

fn derived_codex(state: &AppState, now: DateTime<Utc>) -> Result<Option<Value>, rusqlite::Error> {
    // Newest snapshot first: the first time a date is seen is its latest reading.
    let mut merged: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for row in state
        .store
        .snapshots_with_values_desc("codex", CODEX_MERGE_SNAPSHOTS)?
    {
        let Some(values) = row.values else {
            continue;
        };
        for day in values.daily {
            merged.entry(day.date).or_insert((day.requests, day.tokens));
        }
    }
    if merged.is_empty() {
        return Ok(None);
    }

    let daily: Vec<Value> = merged
        .iter()
        .map(|(date, (requests, tokens))| {
            json!({ "date": date, "requests": requests, "tokens": tokens })
        })
        .collect();

    let today_date = now.with_timezone(&state.tz).date_naive();
    let today_text = today_date.format("%Y-%m-%d").to_string();
    let today = merged.get(&today_text).map(
        |(requests, tokens)| json!({ "date": today_text, "requests": requests, "tokens": tokens }),
    );

    let from_date = today_date - chrono::Duration::days(6);
    let from_text = from_date.format("%Y-%m-%d").to_string();
    let mut week_requests = 0u64;
    let mut week_tokens = 0u64;
    for (date, (requests, tokens)) in &merged {
        if date.as_str() >= from_text.as_str() && date.as_str() <= today_text.as_str() {
            week_requests += requests;
            week_tokens += tokens;
        }
    }
    let last_7_days = json!({
        "from": from_text,
        "to": today_text,
        "requests": week_requests,
        "tokens": week_tokens,
    });

    Ok(Some(json!({
        "daily": daily,
        "today": today.unwrap_or(Value::Null),
        "last_7_days": last_7_days,
    })))
}

fn spend_since(
    points: &[(DateTime<Utc>, f64)],
    latest_at: DateTime<Utc>,
    latest_total: f64,
    start: DateTime<Utc>,
) -> Value {
    // Baseline: the last snapshot before the period start, else the earliest inside it.
    let baseline = points
        .iter()
        .rev()
        .find(|(at, _)| *at < start)
        .or_else(|| points.iter().find(|(at, _)| *at >= start));

    match baseline {
        Some((baseline_at, baseline_total))
            if *baseline_at < latest_at && *baseline_total <= latest_total =>
        {
            let diff = ((latest_total - baseline_total) * 1e6).round() / 1e6;
            json!({
                "amount": diff,
                "currency": "usd",
                "baseline_at": baseline_at.to_rfc3339(),
                "approximate": *baseline_at < start,
            })
        }
        _ => Value::Null,
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    provider: Option<String>,
    limit: Option<u32>,
}

async fn history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HistoryQuery>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let provider = query.provider.unwrap_or_else(|| "openrouter".to_string());
    if !PROVIDERS.contains(&provider.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown provider" })),
        )
            .into_response();
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    match state.store.history(&provider, limit) {
        Ok(rows) => {
            let items: Vec<Value> = rows
                .into_iter()
                .map(|r| {
                    json!({
                        "id": r.id,
                        "provider": r.provider,
                        "fetched_at": r.fetched_at.to_rfc3339(),
                        "outcome": r.outcome,
                        "error": r.error,
                        "values": r.values,
                    })
                })
                .collect();
            Json(json!({ "provider": provider, "snapshots": items })).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}
