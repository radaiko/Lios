//! `/v1/calendar`: today and tomorrow from every calendar source, and the iPhone's
//! upload. Missing data is never an empty day: `days` is `null` until a source was read.

use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Days, NaiveDate, SecondsFormat, Utc};
use chrono_tz::Tz;
use lios_connectors::calendar::{clip, CalendarEvent, When};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::calendar::{daily_counts, on_day};
use crate::connectors::{CALENDAR_CALDAV, CALENDAR_IPHONE};

const SOURCES: [(&str, &str); 2] = [(CALENDAR_IPHONE, "iPhone"), (CALENDAR_CALDAV, "CalDAV")];
const MAX_EVENTS: usize = 2000;

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

fn store_error(e: rusqlite::Error) -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("store error: {e}"),
    )
}

/// A status, its reason and when the source was last read.
pub(crate) type SourceStatus = (&'static str, Option<String>, Option<DateTime<Utc>>);

/// The state of a source that is switched on.
pub(crate) fn source_status(
    state: &AppState,
    id: &str,
    stale_after: Duration,
    now: DateTime<Utc>,
) -> Result<SourceStatus, rusqlite::Error> {
    if id == CALENDAR_CALDAV
        && state
            .registry
            .as_ref()
            .is_some_and(|r| r.caldav().is_none())
    {
        return Ok((
            "not_configured",
            Some("URL, user name and password are needed".to_string()),
            None,
        ));
    }
    let sync = state.store.calendar_sync(id)?;
    let old = |at: DateTime<Utc>| {
        now.signed_duration_since(at)
            .to_std()
            .is_ok_and(|age| age > stale_after)
    };
    let (status, reason) = match (sync.error, sync.last_success_at) {
        (Some(error), _) => ("failed", Some(error)),
        (None, None) if id == CALENDAR_IPHONE => {
            ("pending", Some("the app has not sent it yet".to_string()))
        }
        (None, None) => ("pending", Some("not read yet".to_string())),
        (None, Some(at)) if old(at) => ("stale", Some("not read lately".to_string())),
        (None, Some(_)) => ("ok", None),
    };
    Ok((status, reason, sync.last_success_at))
}

fn times(when: &When) -> (bool, String, String) {
    let stamp = |t: &DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Secs, true);
    match when {
        When::Timed { start, end } => (false, stamp(start), stamp(end)),
        When::AllDay { start, end } => (true, start.to_string(), end.to_string()),
    }
}

/// One day: whole-day events first, then by start. The same event from two sources is
/// listed once.
fn day(events: &[(&str, CalendarEvent)], date: NaiveDate, tz: Tz) -> Value {
    let mut listed: Vec<(&CalendarEvent, Vec<&str>)> = Vec::new();
    for (source, event) in events.iter().filter(|(_, e)| on_day(&e.when, date, tz)) {
        match listed.iter_mut().find(|(e, sources)| {
            e.when == event.when && e.title == event.title && !sources.contains(source)
        }) {
            Some((_, sources)) => sources.push(source),
            None => listed.push((event, vec![source])),
        }
    }
    listed.sort_by_key(|(e, _)| {
        let (all_day, start, _) = times(&e.when);
        (!all_day, start, e.title.clone())
    });
    let events: Vec<Value> = listed
        .into_iter()
        .map(|(event, sources)| {
            let (all_day, start, end) = times(&event.when);
            json!({
                "title": event.title,
                "location": event.location,
                "calendar": event.calendar,
                "sources": sources,
                "all_day": all_day,
                // Dates for whole days (`end` exclusive), times otherwise.
                "start": start,
                "end": end,
            })
        })
        .collect();
    json!({ "date": date.to_string(), "events": events })
}

#[derive(Deserialize)]
pub(crate) struct CalendarQuery {
    /// The phone's timezone: today is the person's, not the server's.
    tz: Option<String>,
}

pub(crate) async fn get_calendar(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CalendarQuery>,
) -> Response {
    if let Err(response) = authorize(&state, &headers) {
        return response;
    }
    let tz = query.tz.and_then(|t| t.parse().ok()).unwrap_or(state.tz);
    match build(&state, tz, Utc::now()) {
        Ok(body) => Json(body).into_response(),
        Err(e) => store_error(e),
    }
}

fn build(state: &AppState, tz: Tz, now: DateTime<Utc>) -> Result<Value, rusqlite::Error> {
    let mut sources = Vec::new();
    let mut events = Vec::new();
    let mut read = false;
    let mut complete = true;
    let mut configured = 0;
    for (id, name) in SOURCES {
        if !state.is_enabled(id) {
            continue;
        }
        let (status, reason, fetched) = source_status(state, id, state.stale_after, now)?;
        sources.push(json!({
            "id": id,
            "name": name,
            "status": status,
            "error": reason,
            "fetched_at": fetched.map(|t| t.to_rfc3339()),
        }));
        if status == "not_configured" {
            continue;
        }
        configured += 1;
        complete &= status == "ok";
        read |= fetched.is_some();
        events.extend(
            state
                .store
                .calendar_events(id)?
                .into_iter()
                .map(|e| (id, e)),
        );
    }
    let today = now.with_timezone(&tz).date_naive();
    let days = read.then(|| {
        [today, today + Days::new(1)]
            .map(|date| day(&events, date, tz))
            .to_vec()
    });
    Ok(json!({
        "generated_at": now.to_rfc3339(),
        "enabled": !sources.is_empty(),
        "sources": sources,
        "complete": configured > 0 && complete,
        "days": days,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadedEvent {
    title: String,
    location: Option<String>,
    calendar: String,
    all_day: bool,
    start: String,
    end: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Upload {
    /// Everything from yesterday on, as far as the app looks; it replaces what was there.
    events: Vec<UploadedEvent>,
}

fn event(uploaded: UploadedEvent) -> Option<CalendarEvent> {
    let when = if uploaded.all_day {
        let start: NaiveDate = uploaded.start.parse().ok()?;
        let end: NaiveDate = uploaded.end.parse().ok()?;
        (end > start).then_some(When::AllDay { start, end })?
    } else {
        let start: DateTime<Utc> = uploaded.start.parse().ok()?;
        let end: DateTime<Utc> = uploaded.end.parse().ok()?;
        (end >= start).then_some(When::Timed { start, end })?
    };
    let title = clip(&uploaded.title);
    Some(CalendarEvent {
        title: if title.is_empty() {
            "(no title)".to_string()
        } else {
            title
        },
        location: uploaded
            .location
            .map(|l| clip(&l))
            .filter(|l| !l.is_empty()),
        calendar: clip(&uploaded.calendar),
        when,
    })
}

pub(crate) fn upload(state: &AppState, body: &Value) -> Response {
    // Refused, so the phone knows not to read its calendars for this.
    if !state.is_enabled(CALENDAR_IPHONE) {
        return error(StatusCode::CONFLICT, "iPhone calendars are turned off");
    }
    // The parse error could quote calendar content.
    let invalid = || error(StatusCode::BAD_REQUEST, "invalid calendar upload");
    let Ok(upload) = Upload::deserialize(body) else {
        return invalid();
    };
    if upload.events.len() > MAX_EVENTS {
        return error(StatusCode::BAD_REQUEST, "too many events");
    }
    let Some(events) = upload
        .events
        .into_iter()
        .map(event)
        .collect::<Option<Vec<_>>>()
    else {
        return invalid();
    };
    let now = Utc::now();
    let today = now.with_timezone(&state.tz).date_naive();
    let daily = daily_counts(&events, today, state.tz);
    match state
        .store
        .replace_calendar(CALENDAR_IPHONE, &events, &daily, now, None)
    {
        Ok(()) => Json(json!({ "accepted": events.len() })).into_response(),
        Err(e) => store_error(e),
    }
}
