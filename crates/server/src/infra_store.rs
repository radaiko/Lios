//! Storage for Infrastructure: the last state of each source, updated in place, and the
//! number of problems per day for the recap.

use chrono::{DateTime, NaiveDate, Utc};
use lios_connector_sdk::InfraFinding;
use rusqlite::{params, OptionalExtension};

use crate::store::Store;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS infra_state (
    source TEXT PRIMARY KEY,
    target TEXT NOT NULL,
    attempt_at TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('ok', 'failed', 'not_connected')),
    error TEXT,
    fetched_at TEXT,
    findings TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS infra_daily (
    source TEXT NOT NULL,
    date TEXT NOT NULL,
    failed INTEGER NOT NULL,
    warning INTEGER NOT NULL,
    PRIMARY KEY (source, date)
);
"#;

#[derive(Debug, Clone)]
pub struct InfraState {
    /// The address the findings were read from.
    pub target: String,
    pub attempt_at: DateTime<Utc>,
    pub outcome: String,
    pub error: Option<String>,
    /// When `findings` were read.
    pub fetched_at: Option<DateTime<Utc>>,
    pub findings: Vec<InfraFinding>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InfraDay {
    pub source: String,
    pub date: String,
    pub failed: u32,
    pub warning: u32,
}

fn parse(at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

impl Store {
    pub fn infra_state(&self, source: &str) -> Result<Option<InfraState>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            "SELECT target, attempt_at, outcome, error, fetched_at, findings
             FROM infra_state WHERE source = ?1",
            params![source],
            |row| {
                let attempt: String = row.get(1)?;
                let fetched: Option<String> = row.get(4)?;
                let findings: String = row.get(5)?;
                Ok(InfraState {
                    target: row.get(0)?,
                    attempt_at: parse(&attempt).unwrap_or_default(),
                    outcome: row.get(2)?,
                    error: row.get(3)?,
                    fetched_at: fetched.as_deref().and_then(parse),
                    findings: serde_json::from_str(&findings).unwrap_or_default(),
                })
            },
        )
        .optional()
    }

    pub fn put_infra_state(&self, source: &str, state: &InfraState) -> Result<(), rusqlite::Error> {
        let findings = serde_json::to_string(&state.findings)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO infra_state
             (source, target, attempt_at, outcome, error, fetched_at, findings)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                source,
                state.target,
                state.attempt_at.to_rfc3339(),
                state.outcome,
                state.error,
                state.fetched_at.map(|t| t.to_rfc3339()),
                findings
            ],
        )?;
        Ok(())
    }

    /// Keep the day's highest numbers: a problem that was fixed still happened.
    pub fn keep_infra_day(
        &self,
        source: &str,
        date: NaiveDate,
        failed: u32,
        warning: u32,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO infra_daily (source, date, failed, warning) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source, date) DO UPDATE
             SET failed = max(failed, excluded.failed), warning = max(warning, excluded.warning)",
            params![source, date.format("%Y-%m-%d").to_string(), failed, warning],
        )?;
        Ok(())
    }

    /// The days from `since` on, oldest first.
    pub fn infra_days(&self, since: NaiveDate) -> Result<Vec<InfraDay>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT source, date, failed, warning FROM infra_daily
             WHERE date >= ?1 ORDER BY date, source",
        )?;
        let rows = stmt.query_map(params![since.format("%Y-%m-%d").to_string()], |row| {
            Ok(InfraDay {
                source: row.get(0)?,
                date: row.get(1)?,
                failed: row.get(2)?,
                warning: row.get(3)?,
            })
        })?;
        rows.collect()
    }
}
