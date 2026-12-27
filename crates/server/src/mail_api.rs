//! `/v1/mail`: what the Mail screen reads and writes. Missing data is never a 0: counts
//! are `null` for an account that has never synced.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::api::{authorize, AppState};
use crate::connectors::MAIL;
use crate::mail::{provider, MailService};
use crate::mail_classify::Bucket;
use crate::mail_store::{MailAction, MailItem, MailSync};

const LIST_LIMIT: u32 = 200;
const MAX_READ_REQUEST: usize = 500;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn store_error(e: rusqlite::Error) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("store error: {e}"),
    )
}

fn service(state: &AppState, headers: &HeaderMap) -> Result<Arc<MailService>, Response> {
    authorize(state, headers)?;
    state
        .mail
        .clone()
        .ok_or_else(|| error(StatusCode::SERVICE_UNAVAILABLE, "Mail is not available"))
}

/// `(status, error_kind, reason)` of an account, from its last sync.
pub(crate) fn account_status(
    sync: &MailSync,
    stale_after: Duration,
    now: DateTime<Utc>,
) -> (&'static str, Option<String>, Option<String>) {
    let old = |at: DateTime<Utc>| {
        now.signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age > stale_after)
    };
    match (&sync.error_kind, sync.last_success_at) {
        (Some(kind), _) => (
            if kind == "not_connected" {
                "not_connected"
            } else {
                "stale"
            },
            Some(kind.clone()),
            sync.error.clone(),
        ),
        (None, None) => (
            "stale",
            Some("not_fetched".to_string()),
            Some("not fetched yet".to_string()),
        ),
        (None, Some(at)) if old(at) => (
            "stale",
            Some("old".to_string()),
            Some("the last sync is older than the stale limit".to_string()),
        ),
        (None, Some(_)) => ("ok", None, None),
    }
}

#[derive(Deserialize)]
pub(crate) struct MailQuery {
    /// Count mail as new since this time instead of the stored last-opened time, so a
    /// refresh keeps the numbers of the current visit.
    since: Option<DateTime<Utc>>,
}

pub(crate) async fn get_mail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<MailQuery>,
) -> Response {
    let mail = match service(&state, &headers) {
        Ok(mail) => mail,
        Err(response) => return response,
    };
    match build(&state, &mail, query.since, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => store_error(e),
    }
}

fn zero_counts() -> Map<String, Value> {
    Bucket::ALL
        .iter()
        .map(|b| b.as_str())
        .chain(["unclassified"])
        .map(|name| (name.to_string(), json!(0)))
        .collect()
}

fn add(counts: &mut Map<String, Value>, bucket: Option<Bucket>, n: u64) {
    let name = bucket.map_or("unclassified", Bucket::as_str);
    let old = counts.get(name).and_then(Value::as_u64).unwrap_or(0);
    counts.insert(name.to_string(), json!(old + n));
}

fn build(
    state: &AppState,
    mail: &MailService,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<Value, rusqlite::Error> {
    let last_opened = state.store.mail_last_opened()?;
    let since = since.or(last_opened);
    let mut accounts = Vec::new();
    let mut items: Vec<MailItem> = Vec::new();
    let mut total: Option<Map<String, Value>> = None;
    let settings = mail.settings();
    let mut complete = !settings.accounts.is_empty();

    for account in &settings.accounts {
        let sync = state.store.mail_sync(account)?;
        let (status, error_kind, reason) = account_status(&sync, state.stale_after, now);
        complete &= status == "ok";

        let counts = if sync.last_success_at.is_some() {
            let mut counts = zero_counts();
            let total = total.get_or_insert_with(zero_counts);
            for (bucket, n) in state.store.mail_counts(account, since)? {
                add(&mut counts, bucket, n);
                add(total, bucket, n);
            }
            Some(counts)
        } else {
            None
        };
        accounts.push(json!({
            "account": account,
            "provider": provider(account),
            "status": status,
            "error_kind": error_kind,
            "reason": reason,
            "last_success_at": sync.last_success_at.map(|t| t.to_rfc3339()),
            "last_attempt_at": sync.last_attempt_at.map(|t| t.to_rfc3339()),
            "counts": counts,
        }));
        items.extend(state.store.mail_items(account, LIST_LIMIT)?);
    }

    items.sort_by(|a, b| {
        b.received_at
            .cmp(&a.received_at)
            .then(b.fetched_at.cmp(&a.fetched_at))
    });
    items.truncate(LIST_LIMIT as usize);
    let items: Vec<Value> = items
        .iter()
        .map(|m| {
            json!({
                "account": m.account,
                "email_id": m.email_id,
                "subject": m.subject,
                "sender": m.sender_name,
                "received_at": m.received_at.to_rfc3339(),
                "snippet": m.snippet,
                "bucket": m.bucket.map_or("unclassified", Bucket::as_str),
                "corrected": m.corrected,
                "read_state": m.read_state,
                "failed_action": m.failed_action,
                "new": since.is_none_or(|since| m.fetched_at.timestamp_millis() > since.timestamp_millis()),
            })
        })
        .collect();

    let (classifier, classifier_reason) = mail.classifier_status();
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "enabled": state.is_enabled(MAIL),
        "last_opened_at": last_opened.map(|t| t.to_rfc3339()),
        "since": since.map(|t| t.to_rfc3339()),
        "accounts": accounts,
        // Sums the accounts that have data; `complete` says whether that is all of them.
        "counts": total,
        "complete": complete,
        "classifier": { "status": classifier, "reason": classifier_reason },
        "items": items,
    }))
}

#[derive(Deserialize)]
pub(crate) struct OpenedBody {
    /// `generated_at` of the list the app showed, so mail stored after it stays new.
    seen_until: DateTime<Utc>,
}

pub(crate) async fn opened(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<OpenedBody>,
) -> Response {
    if let Err(response) = service(&state, &headers) {
        return response;
    }
    // Never later than now: a wrong clock must not hide future mail.
    let at = body.seen_until.min(Utc::now());
    match state
        .store
        .set_mail_opened(at)
        .and_then(|()| state.store.mail_last_opened())
    {
        Ok(stored) => {
            Json(json!({ "last_opened_at": stored.map(|t| t.to_rfc3339()) })).into_response()
        }
        Err(e) => store_error(e),
    }
}

#[derive(Deserialize)]
pub(crate) struct ItemRef {
    account: String,
    email_id: String,
}

#[derive(Deserialize)]
pub(crate) struct ReadBody {
    items: Vec<ItemRef>,
}

/// Queue mails to be marked read at the next sync; the list shows each one's result.
pub(crate) async fn mark_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ReadBody>,
) -> Response {
    let mail = match service(&state, &headers) {
        Ok(mail) => mail,
        Err(response) => return response,
    };
    if body.items.is_empty() || body.items.len() > MAX_READ_REQUEST {
        return error(StatusCode::BAD_REQUEST, "items must hold 1 to 500 mails");
    }
    let accounts = mail.settings().accounts;
    let mut results = Vec::new();
    for item in body.items {
        let state_text = if accounts.contains(&item.account) {
            match state.store.request_mail_read(&item.account, &item.email_id) {
                Ok(found) => found,
                Err(e) => return store_error(e),
            }
        } else {
            None
        };
        results.push(json!({
            "account": item.account,
            "email_id": item.email_id,
            "read_state": state_text.as_deref().unwrap_or("not_found"),
        }));
    }
    Json(json!({ "items": results })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct ActionBody {
    action: String,
    items: Vec<ItemRef>,
}

/// Archive mails or move them to the Trash. Queued, and sent right away.
pub(crate) async fn act(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ActionBody>,
) -> Response {
    let mail = match service(&state, &headers) {
        Ok(mail) => mail,
        Err(response) => return response,
    };
    let action = match body.action.as_str() {
        "archive" => MailAction::Archive,
        "delete" => MailAction::Delete,
        _ => return error(StatusCode::BAD_REQUEST, "action must be archive or delete"),
    };
    if body.items.is_empty() || body.items.len() > MAX_READ_REQUEST {
        return error(StatusCode::BAD_REQUEST, "items must hold 1 to 500 mails");
    }
    let accounts = mail.settings().accounts;
    let mut queued = 0;
    for item in body.items {
        if !accounts.contains(&item.account) {
            continue;
        }
        match state
            .store
            .request_mail_action(&item.account, &item.email_id, action)
        {
            Ok(found) => queued += u32::from(found),
            Err(e) => return store_error(e),
        }
    }
    if queued == 0 {
        return error(StatusCode::NOT_FOUND, "unknown mail");
    }
    // Do not make the owner wait for the next interval.
    tokio::spawn(mail.recheck());
    Json(json!({ "queued": queued })).into_response()
}

#[derive(Deserialize)]
pub(crate) struct BucketBody {
    account: String,
    email_id: String,
    bucket: String,
}

/// The owner corrects a category; later mail from the sender is classified with it.
pub(crate) async fn correct_bucket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BucketBody>,
) -> Response {
    let mail = match service(&state, &headers) {
        Ok(mail) => mail,
        Err(response) => return response,
    };
    let Some(bucket) = Bucket::parse(&body.bucket) else {
        return error(StatusCode::BAD_REQUEST, "unknown bucket");
    };
    if !mail.settings().accounts.contains(&body.account) {
        return error(StatusCode::NOT_FOUND, "unknown mail");
    }
    match state
        .store
        .correct_mail_bucket(&body.account, &body.email_id, bucket, Utc::now())
    {
        Ok(true) => Json(json!({ "bucket": bucket.as_str() })).into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "unknown mail"),
        Err(e) => store_error(e),
    }
}
