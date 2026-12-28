//! The calendar sources: CalDAV is read once per interval, the iPhone's calendars arrive
//! as uploads. Both end up in the same tables.
//!
//! Titles, locations and calendar names are never logged.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use lios_connectors::caldav::{self, CalDavEndpoint};
use lios_connectors::calendar::{CalendarEvent, When, Window};
use tracing::{info, warn};

use crate::connectors::{Registry, CALENDAR_CALDAV};
use crate::store::Store;

/// How far ahead sources are read, so the view stays right for a while without one.
const DAYS_AHEAD: u64 = 8;
const RECHECK_WAIT: Duration = Duration::from_secs(20);
/// All calendars of one account.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// The start of a day in `tz`.
pub fn midnight(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let naive = date.and_time(NaiveTime::MIN);
    tz.from_local_datetime(&naive)
        .earliest()
        .map_or_else(|| naive.and_utc(), |t| t.with_timezone(&Utc))
}

/// Whether an event takes place on `date` as seen in `tz`.
pub fn on_day(when: &When, date: NaiveDate, tz: Tz) -> bool {
    match when {
        When::AllDay { start, end } => *start <= date && date < *end,
        When::Timed { start, end } => {
            let from = midnight(date, tz);
            let to = midnight(date + Days::new(1), tz);
            *start < to && (*end > from || *start >= from)
        }
    }
}

/// What to remember per day of a read: yesterday and today, which later reads drop.
pub fn daily_counts(events: &[CalendarEvent], today: NaiveDate, tz: Tz) -> Vec<(NaiveDate, u64)> {
    [today - Days::new(1), today]
        .into_iter()
        .map(|date| {
            let count = events.iter().filter(|e| on_day(&e.when, date, tz)).count();
            (date, count as u64)
        })
        .collect()
}

pub struct CalendarService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    http: reqwest::Client,
    tz: Tz,
    syncing: tokio::sync::Mutex<()>,
}

impl CalendarService {
    pub fn new(registry: Arc<Registry>, store: Arc<Store>, tz: Tz) -> Result<Self, reqwest::Error> {
        Ok(Self {
            registry,
            store,
            http: caldav::client()?,
            tz,
            syncing: Default::default(),
        })
    }

    pub async fn run_loop(self: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.sync().await;
        }
    }

    /// Read now, after a settings change.
    pub async fn recheck(self: Arc<Self>) {
        let service = self.clone();
        let synced = tokio::spawn(async move { service.sync().await });
        let _ = tokio::time::timeout(RECHECK_WAIT, synced).await;
    }

    pub async fn sync(&self) {
        let _running = self.syncing.lock().await;
        if let Some(endpoint) = self.registry.caldav() {
            self.sync_caldav(&endpoint).await;
        }
    }

    async fn sync_caldav(&self, endpoint: &CalDavEndpoint) {
        let now = Utc::now();
        let today = now.with_timezone(&self.tz).date_naive();
        let window = Window {
            from: midnight(today - Days::new(1), self.tz),
            to: midnight(today + Days::new(DAYS_AHEAD), self.tz),
        };
        let fetched = tokio::time::timeout(
            FETCH_TIMEOUT,
            caldav::fetch(&self.http, endpoint, window, self.tz),
        )
        .await;
        // The account was changed while it was read.
        if self.registry.caldav().as_ref() != Some(endpoint) {
            return;
        }
        let stored = match fetched {
            Ok(Ok(caldav::Fetched {
                mut events,
                unread,
                keep,
                unreadable,
            })) => {
                info!(
                    events = events.len(),
                    unread = unread.len(),
                    unreadable,
                    "calendar read over CalDAV"
                );
                // What an unread calendar held before is still the best known.
                if !keep.is_empty() {
                    match self.store.calendar_events(CALENDAR_CALDAV) {
                        Ok(before) => {
                            events.extend(before.into_iter().filter(|e| keep.contains(&e.calendar)))
                        }
                        Err(e) => warn!(error = %e, "failed to read the stored calendar"),
                    }
                }
                let mut problems = Vec::new();
                if !unread.is_empty() {
                    problems.push(format!("could not be read: {}", unread.join(", ")));
                }
                if unreadable > 0 {
                    problems.push(format!("entries that could not be read: {unreadable}"));
                }
                let error = (!problems.is_empty()).then(|| problems.join("; "));
                let daily = daily_counts(&events, today, self.tz);
                self.store
                    .replace_calendar(CALENDAR_CALDAV, &events, &daily, now, error.as_deref())
            }
            Ok(Err(e)) => {
                warn!("CalDAV failed: {e}");
                self.store
                    .calendar_failed(CALENDAR_CALDAV, &e.to_string(), now)
            }
            Err(_) => self.store.calendar_failed(
                CALENDAR_CALDAV,
                "the calendar server did not answer in time",
                now,
            ),
        };
        if let Err(e) = stored {
            warn!(error = %e, "failed to store the calendar");
        }
    }
}
