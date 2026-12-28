//! `/v1/news`: what the News screen reads and writes. A feed that cannot be read and a
//! prefilter that cannot run are said, never shown as an empty list.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::connectors::{NewsFeed, NEWS};
use crate::news::NewsService;
use crate::news_rank::prompt_version;
use crate::news_store::FeedState;

const LIST_LIMIT: u32 = 200;
const MAX_SEEN_REQUEST: usize = 500;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn store_error(e: rusqlite::Error) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("store error: {e}"),
    )
}

fn service(state: &AppState, headers: &HeaderMap) -> Result<Arc<NewsService>, Response> {
    authorize(state, headers)?;
    state
        .news
        .clone()
        .ok_or_else(|| error(StatusCode::SERVICE_UNAVAILABLE, "News is not available"))
}

/// `(status, reason)` of a feed, from its last fetch.
pub(crate) fn feed_status(
    state: &FeedState,
    stale_after: Duration,
    now: DateTime<Utc>,
) -> (&'static str, Option<String>) {
    let old = |at: DateTime<Utc>| {
        now.signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age > stale_after)
    };
    match (&state.error, state.last_success_at) {
        (Some(error), _) => ("failed", Some(error.clone())),
        (None, None) => ("pending", Some("not fetched yet".to_string())),
        (None, Some(at)) if old(at) => (
            "stale",
            Some("the last fetch is older than the stale limit".to_string()),
        ),
        (None, Some(_)) => ("ok", None),
    }
}

/// One configured feed with its settings and status.
pub(crate) fn feed_json(
    state: &AppState,
    feed: &NewsFeed,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let stored = state.store.news_feed(&feed.url)?;
    let (status, reason) = feed_status(&stored, state.stale_after, now);
    Ok(json!({
        "url": feed.url,
        "name": feed.name,
        "include": feed.include,
        "exclude": feed.exclude,
        "status": status,
        "error": reason,
        "last_success_at": stored.last_success_at.map(|t| t.to_rfc3339()),
        // New articles left out at the last fetch that had more than the cap.
        "skipped": stored.skipped,
    }))
}

#[derive(Deserialize)]
pub(crate) struct NewsQuery {
    /// `relevant` (default) or `all`.
    filter: Option<String>,
}

pub(crate) async fn get_news(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<NewsQuery>,
) -> Response {
    let news = match service(&state, &headers) {
        Ok(news) => news,
        Err(response) => return response,
    };
    let relevant_only = match query.filter.as_deref() {
        None | Some("relevant") => true,
        Some("all") => false,
        Some(_) => return error(StatusCode::BAD_REQUEST, "filter must be relevant or all"),
    };
    match build(&state, &news, relevant_only, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => store_error(e),
    }
}

fn build(
    state: &AppState,
    news: &NewsService,
    relevant_only: bool,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let settings = news.settings();
    let urls = settings.urls();
    // Without a prompt nothing is filtered and old verdicts are not shown.
    let filtering = !settings.prompt.is_empty();
    let version = prompt_version(&settings.prompt);

    let mut feeds = Vec::new();
    let mut fetched = false;
    for feed in &settings.feeds {
        let value = feed_json(state, feed, now)?;
        fetched |= !value["last_success_at"].is_null();
        feeds.push(value);
    }
    let items: Vec<Value> = state
        .store
        .news_items(&urls, filtering, filtering && relevant_only, LIST_LIMIT)?
        .into_iter()
        .map(|item| {
            let keep = item.keep.filter(|_| filtering);
            let source = settings
                .feeds
                .iter()
                .find(|f| f.url == item.feed)
                .map_or(item.source, |f| f.name.clone());
            json!({
                "id": item.id,
                "title": item.title,
                "url": item.url,
                "source": source,
                "published_at": item.published_at.map(|t| t.to_rfc3339()),
                "first_seen_at": item.first_seen_at.to_rfc3339(),
                "verdict": keep.map(|k| if k { "keep" } else { "drop" }),
                "score": keep.and(item.score),
                "reason": keep.and(item.reason),
                // Judged under an earlier prompt.
                "stale": keep.is_some() && item.prompt_version.as_deref() != Some(&version),
                "seen": item.seen,
            })
        })
        .collect();
    let (ai, reason) = news.ai_status();
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "enabled": state.is_enabled(NEWS),
        "filter": if relevant_only { "relevant" } else { "all" },
        "feeds": feeds,
        "ai": {
            "status": ai,
            "reason": reason,
            "model": settings.model,
            "pending": if filtering { state.store.news_pending(&urls)? } else { 0 },
            "stale": if filtering { state.store.news_stale(&urls, &version)? } else { 0 },
        },
        // `null`, never 0, while no feed was ever read.
        "unread_relevant": fetched
            .then(|| state.store.news_unread(&urls, filtering))
            .transpose()?,
        "items": items,
    }))
}

#[derive(Deserialize)]
pub(crate) struct SeenBody {
    ids: Vec<i64>,
}

pub(crate) async fn mark_seen(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<SeenBody>,
) -> Response {
    if let Err(response) = service(&state, &headers) {
        return response;
    }
    if body.ids.is_empty() || body.ids.len() > MAX_SEEN_REQUEST {
        return error(StatusCode::BAD_REQUEST, "ids must hold 1 to 500 items");
    }
    match state.store.mark_news_seen(&body.ids, Utc::now()) {
        Ok(found) => Json(json!({ "seen": found })).into_response(),
        Err(e) => store_error(e),
    }
}

/// Judge the items with a verdict from an earlier prompt again, in the background.
pub(crate) async fn rerank(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let news = match service(&state, &headers) {
        Ok(news) => news,
        Err(response) => return response,
    };
    let settings = news.settings();
    if settings.prompt.is_empty() {
        return error(StatusCode::BAD_REQUEST, "no prompt is set");
    }
    if settings.ranker.is_none() {
        return error(StatusCode::CONFLICT, "needs model key");
    }
    match state
        .store
        .queue_news_rerank(&settings.urls(), &prompt_version(&settings.prompt))
    {
        Ok(queued) => {
            news.rank_later();
            Json(json!({ "queued": queued })).into_response()
        }
        Err(e) => store_error(e),
    }
}
