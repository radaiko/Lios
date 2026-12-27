//! Storage for Car and Solar: append-only snapshots per instance, and the daily values
//! the recap needs. A day without data has no row.

use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::store::Store;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS home_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('ok', 'failed', 'not_connected')),
    error TEXT,
    payload TEXT
);
CREATE INDEX IF NOT EXISTS idx_home_snapshots_source ON home_snapshots (source, id);
CREATE TRIGGER IF NOT EXISTS home_snapshots_no_update
    BEFORE UPDATE ON home_snapshots
    BEGIN
        SELECT RAISE(ABORT, 'history is append-only: snapshots cannot be updated');
    END;
CREATE TRIGGER IF NOT EXISTS home_snapshots_no_delete
    BEFORE DELETE ON home_snapshots
    BEGIN
        SELECT RAISE(ABORT, 'history is append-only: snapshots cannot be deleted');
    END;
CREATE TABLE IF NOT EXISTS daily_values (
    source TEXT NOT NULL,
    metric TEXT NOT NULL,
    date TEXT NOT NULL,
    value REAL NOT NULL,
    unit TEXT NOT NULL,
    origin TEXT NOT NULL CHECK (origin IN ('live', 'statistics')),
    PRIMARY KEY (source, metric, date)
);
CREATE TABLE IF NOT EXISTS backfills (
    source TEXT NOT NULL,
    metric TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    done_through TEXT NOT NULL,
    PRIMARY KEY (source, metric)
);
"#;

pub const SOLAR: &str = "solar_kwh";
pub const CHARGED: &str = "charged_kwh";
pub const ODOMETER: &str = "odometer";

#[derive(Debug, Clone, PartialEq)]
pub struct HomeSnapshot {
    pub fetched_at: DateTime<Utc>,
    pub outcome: String,
    pub error: Option<String>,
    pub payload: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DailyValue {
    pub date: NaiveDate,
    pub value: f64,
    pub unit: String,
}

fn date_text(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

impl Store {
    pub fn record_home(
        &self,
        source: &str,
        fetched_at: DateTime<Utc>,
        outcome: &str,
        error: Option<&str>,
        payload: Option<&Value>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO home_snapshots (source, fetched_at, outcome, error, payload)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                source,
                fetched_at.to_rfc3339(),
                outcome,
                error,
                payload.map(Value::to_string)
            ],
        )?;
        Ok(())
    }

    /// The last attempt, or the last successful one.
    pub fn latest_home(
        &self,
        source: &str,
        only_ok: bool,
    ) -> Result<Option<HomeSnapshot>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            "SELECT fetched_at, outcome, error, payload FROM home_snapshots
             WHERE source = ?1 AND (?2 = 0 OR outcome = 'ok') ORDER BY id DESC LIMIT 1",
            params![source, only_ok],
            |row| {
                let at: String = row.get(0)?;
                let payload: Option<String> = row.get(3)?;
                Ok(HomeSnapshot {
                    fetched_at: DateTime::parse_from_rfc3339(&at)
                        .map(|t| t.with_timezone(&Utc))
                        .unwrap_or_default(),
                    outcome: row.get(1)?,
                    error: row.get(2)?,
                    payload: payload.and_then(|p| serde_json::from_str(&p).ok()),
                })
            },
        )
        .optional()
    }

    /// Store one day. A live reading never replaces what the statistics said.
    pub fn put_daily_value(
        &self,
        source: &str,
        metric: &str,
        date: NaiveDate,
        value: f64,
        unit: &str,
        origin: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO daily_values (source, metric, date, value, unit, origin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (source, metric, date) DO UPDATE
             SET value = excluded.value, unit = excluded.unit, origin = excluded.origin
             WHERE excluded.origin = 'statistics' OR daily_values.origin = 'live'",
            params![source, metric, date_text(date), value, unit, origin],
        )?;
        Ok(())
    }

    /// The days from `since` on, oldest first.
    pub fn daily_values(
        &self,
        source: &str,
        metric: &str,
        since: NaiveDate,
    ) -> Result<Vec<DailyValue>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT date, value, unit FROM daily_values
             WHERE source = ?1 AND metric = ?2 AND date >= ?3 ORDER BY date",
        )?;
        let rows = stmt.query_map(params![source, metric, date_text(since)], |row| {
            let date: String = row.get(0)?;
            Ok(DailyValue {
                date: date.parse().unwrap_or_default(),
                value: row.get(1)?,
                unit: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    /// The last day already read from the statistics of this entity.
    pub fn backfilled_through(
        &self,
        source: &str,
        metric: &str,
        entity_id: &str,
    ) -> Result<Option<NaiveDate>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let text: Option<String> = conn
            .query_row(
                "SELECT done_through FROM backfills
                 WHERE source = ?1 AND metric = ?2 AND entity_id = ?3",
                params![source, metric, entity_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(text.and_then(|t| t.parse().ok()))
    }

    pub fn set_backfilled_through(
        &self,
        source: &str,
        metric: &str,
        entity_id: &str,
        date: NaiveDate,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO backfills (source, metric, entity_id, done_through)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source, metric) DO UPDATE
             SET entity_id = excluded.entity_id, done_through = excluded.done_through",
            params![source, metric, entity_id, date_text(date)],
        )?;
        Ok(())
    }
}
