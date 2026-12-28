//! Calendar tables. `calendar_events` is each source's current view of the coming days
//! and is replaced as a whole. `calendar_daily` keeps how many events a day had, for the
//! recap; no content is kept beyond the current view.

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use lios_connectors::calendar::{CalendarEvent, When};
use rusqlite::{params, OptionalExtension};

use crate::store::Store;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS calendar_events (
    source TEXT NOT NULL,
    title TEXT NOT NULL,
    location TEXT,
    calendar TEXT NOT NULL,
    all_day INTEGER NOT NULL,
    start TEXT NOT NULL,
    end TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS calendar_sync (
    source TEXT PRIMARY KEY,
    last_attempt_at TEXT NOT NULL,
    last_success_at TEXT,
    error TEXT
);
CREATE TABLE IF NOT EXISTS calendar_daily (
    source TEXT NOT NULL,
    date TEXT NOT NULL,
    events INTEGER NOT NULL,
    PRIMARY KEY (source, date)
);
"#;

#[derive(Debug, Clone, Default)]
pub struct CalendarSync {
    pub last_success_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn columns(when: &When) -> (bool, String, String) {
    match when {
        When::Timed { start, end } => (false, stamp(*start), stamp(*end)),
        When::AllDay { start, end } => (true, start.to_string(), end.to_string()),
    }
}

fn when(all_day: bool, start: &str, end: &str) -> Option<When> {
    Some(if all_day {
        When::AllDay {
            start: start.parse().ok()?,
            end: end.parse().ok()?,
        }
    } else {
        When::Timed {
            start: start.parse().ok()?,
            end: end.parse().ok()?,
        }
    })
}

impl Store {
    /// The source was read: this is now all it has. `error` says what was left unread.
    pub fn replace_calendar(
        &self,
        source: &str,
        events: &[CalendarEvent],
        daily: &[(NaiveDate, u64)],
        at: DateTime<Utc>,
        error: Option<&str>,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM calendar_events WHERE source = ?1",
            params![source],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO calendar_events (source, title, location, calendar, all_day,
                     start, end) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for event in events {
                let (all_day, start, end) = columns(&event.when);
                insert.execute(params![
                    source,
                    event.title,
                    event.location,
                    event.calendar,
                    all_day,
                    start,
                    end
                ])?;
            }
            let mut count = tx.prepare(
                "INSERT INTO calendar_daily (source, date, events) VALUES (?1, ?2, ?3)
                 ON CONFLICT(source, date) DO UPDATE SET events = ?3",
            )?;
            for (date, events) in daily {
                count.execute(params![source, date.to_string(), *events as i64])?;
            }
        }
        tx.execute(
            "INSERT INTO calendar_sync (source, last_attempt_at, last_success_at, error)
             VALUES (?1, ?2, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET last_attempt_at = ?2, last_success_at = ?2,
                 error = ?3",
            params![source, stamp(at), error],
        )?;
        tx.commit()
    }

    /// The events read last stay.
    pub fn calendar_failed(
        &self,
        source: &str,
        error: &str,
        at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO calendar_sync (source, last_attempt_at, error) VALUES (?1, ?2, ?3)
             ON CONFLICT(source) DO UPDATE SET last_attempt_at = ?2, error = ?3",
            params![source, stamp(at), error],
        )?;
        Ok(())
    }

    /// Forget what a source delivered, when it now is another account.
    pub fn forget_calendar(&self, source: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "DELETE FROM calendar_events WHERE source = ?1",
            params![source],
        )?;
        conn.execute(
            "DELETE FROM calendar_sync WHERE source = ?1",
            params![source],
        )?;
        Ok(())
    }

    pub fn calendar_sync(&self, source: &str) -> Result<CalendarSync, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let row = conn
            .query_row(
                "SELECT last_success_at, error FROM calendar_sync WHERE source = ?1",
                params![source],
                |row| {
                    Ok(CalendarSync {
                        last_success_at: row
                            .get::<_, Option<String>>(0)?
                            .and_then(|t| t.parse().ok()),
                        error: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn calendar_events(&self, source: &str) -> Result<Vec<CalendarEvent>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT title, location, calendar, all_day, start, end FROM calendar_events
             WHERE source = ?1",
        )?;
        let rows = stmt.query_map(params![source], |row| {
            let (start, end): (String, String) = (row.get(4)?, row.get(5)?);
            Ok(when(row.get(3)?, &start, &end).map(|when| CalendarEvent {
                title: row.get(0).unwrap_or_default(),
                location: row.get(1).unwrap_or_default(),
                calendar: row.get(2).unwrap_or_default(),
                when,
            }))
        })?;
        Ok(rows
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .flatten()
            .collect())
    }
}
