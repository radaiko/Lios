use std::path::Path;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use lios_connector_sdk::ProviderValues;
use rusqlite::{params, Connection};

#[derive(Debug, Clone)]
pub struct SnapshotRow {
    pub id: i64,
    pub provider: String,
    pub fetched_at: DateTime<Utc>,
    pub outcome: String,
    pub error: Option<String>,
    pub values: Option<ProviderValues>,
}

#[derive(Debug, Clone)]
pub struct NewHealthMeasurement {
    pub client_id: String,
    pub metric: String,
    pub value: f64,
    pub unit: String,
    pub measured_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct HealthMeasurement {
    pub client_id: String,
    pub metric: String,
    pub value: f64,
    pub unit: String,
    pub measured_at: DateTime<Utc>,
}

pub struct Store {
    pub(crate) conn: Mutex<Connection>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    provider TEXT NOT NULL,
    fetched_at TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('ok', 'failed', 'not_connected')),
    error TEXT,
    payload TEXT
);
CREATE INDEX IF NOT EXISTS idx_snapshots_provider_time
    ON snapshots (provider, fetched_at);
CREATE TRIGGER IF NOT EXISTS snapshots_no_update
    BEFORE UPDATE ON snapshots
    BEGIN
        SELECT RAISE(ABORT, 'history is append-only: snapshots cannot be updated');
    END;
CREATE TRIGGER IF NOT EXISTS snapshots_no_delete
    BEFORE DELETE ON snapshots
    BEGIN
        SELECT RAISE(ABORT, 'history is append-only: snapshots cannot be deleted');
    END;
CREATE TABLE IF NOT EXISTS daily_usage (
    provider TEXT NOT NULL,
    date TEXT NOT NULL,
    requests INTEGER NOT NULL,
    tokens INTEGER NOT NULL,
    PRIMARY KEY (provider, date)
);
CREATE TABLE IF NOT EXISTS daily_coverage (
    provider TEXT PRIMARY KEY,
    covered_from TEXT NOT NULL,
    covered_to TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS health_measurements (
    kind TEXT NOT NULL,
    client_id TEXT NOT NULL,
    metric TEXT NOT NULL,
    value REAL NOT NULL,
    unit TEXT NOT NULL,
    measured_at TEXT NOT NULL,
    PRIMARY KEY (kind, client_id)
);
CREATE INDEX IF NOT EXISTS idx_health_measurements_time
    ON health_measurements (kind, metric, measured_at);
CREATE TABLE IF NOT EXISTS uploads (
    kind TEXT PRIMARY KEY,
    last_uploaded_at TEXT NOT NULL
);
"#;

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, rusqlite::Error> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, rusqlite::Error> {
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(crate::mail_store::SCHEMA)?;
        conn.execute_batch(crate::home_store::SCHEMA)?;
        conn.execute_batch(crate::news_store::SCHEMA)?;
        conn.execute_batch(crate::calendar_store::SCHEMA)?;
        conn.execute_batch(crate::documents_store::SCHEMA)?;
        conn.execute_batch(crate::infra_store::SCHEMA)?;
        conn.execute_batch(crate::t3_usage_store::SCHEMA)?;
        conn.execute_batch(crate::hermes_usage_store::SCHEMA)?;
        crate::t3_usage_store::migrate(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Append one fetch attempt. The history is never updated or deleted.
    pub fn record(
        &self,
        provider: &str,
        fetched_at: DateTime<Utc>,
        outcome: &str,
        error: Option<&str>,
        values: Option<&ProviderValues>,
    ) -> Result<i64, rusqlite::Error> {
        let payload = match values {
            Some(v) => Some(
                serde_json::to_string(v)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
            ),
            None => None,
        };
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO snapshots (provider, fetched_at, outcome, error, payload)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![provider, fetched_at.to_rfc3339(), outcome, error, payload],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn latest_attempt(&self, provider: &str) -> Result<Option<SnapshotRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, provider, fetched_at, outcome, error, payload
             FROM snapshots WHERE provider = ?1
             ORDER BY fetched_at DESC, id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![provider], row_from_sql)?;
        rows.next().transpose()
    }

    pub fn last_ok(&self, provider: &str) -> Result<Option<SnapshotRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, provider, fetched_at, outcome, error, payload
             FROM snapshots WHERE provider = ?1 AND outcome = 'ok' AND payload IS NOT NULL
             ORDER BY fetched_at DESC, id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![provider], row_from_sql)?;
        rows.next().transpose()
    }

    /// Successful rows fetched at or after `since`, oldest first.
    pub fn ok_since(
        &self,
        provider: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<SnapshotRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, provider, fetched_at, outcome, error, payload
             FROM snapshots
             WHERE provider = ?1 AND outcome = 'ok' AND payload IS NOT NULL AND fetched_at >= ?2
             ORDER BY fetched_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![provider, since.to_rfc3339()], row_from_sql)?;
        rows.collect()
    }

    /// Most recent rows for a provider, newest first (for the recap / history view).
    pub fn history(&self, provider: &str, limit: u32) -> Result<Vec<SnapshotRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, provider, fetched_at, outcome, error, payload
             FROM snapshots WHERE provider = ?1
             ORDER BY fetched_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![provider, limit], row_from_sql)?;
        rows.collect()
    }

    /// Snapshots that carry a payload, newest first (for daily-series merging).
    /// Failed and not-connected rows can carry traffic history alongside their error.
    pub fn snapshots_with_values_desc(
        &self,
        provider: &str,
        limit: u32,
    ) -> Result<Vec<SnapshotRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, provider, fetched_at, outcome, error, payload
             FROM snapshots WHERE provider = ?1 AND payload IS NOT NULL
             ORDER BY fetched_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![provider, limit], row_from_sql)?;
        rows.collect()
    }

    /// Upsert per-day traffic counters (latest reading of a date wins; older dates stay).
    pub fn upsert_daily(
        &self,
        provider: &str,
        days: &[lios_connector_sdk::DailyUsage],
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO daily_usage (provider, date, requests, tokens)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(provider, date) DO UPDATE SET
                     requests = excluded.requests,
                     tokens = excluded.tokens",
            )?;
            for day in days {
                stmt.execute(params![
                    provider,
                    day.date,
                    day.requests as i64,
                    day.tokens as i64
                ])?;
            }
        }
        tx.commit()
    }

    /// Record the day range a provider's daily series fully covers (expanding, never
    /// shrinking: an older fetch keeps the days that have since dropped out of its window).
    pub fn upsert_daily_coverage(
        &self,
        provider: &str,
        from: &str,
        to: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO daily_coverage (provider, covered_from, covered_to)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(provider) DO UPDATE SET
                 covered_from = MIN(daily_coverage.covered_from, excluded.covered_from),
                 covered_to = MAX(daily_coverage.covered_to, excluded.covered_to)",
            params![provider, from, to],
        )?;
        Ok(())
    }

    pub fn daily_coverage(
        &self,
        provider: &str,
    ) -> Result<Option<(String, String)>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT covered_from, covered_to FROM daily_coverage WHERE provider = ?1")?;
        let mut rows = stmt.query_map(params![provider], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.next().transpose()
    }

    /// Sum requests/tokens for dates in inclusive range `from..=to`.
    pub fn daily_sum(
        &self,
        provider: &str,
        from: &str,
        to: &str,
    ) -> Result<(u64, u64), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            "SELECT COALESCE(SUM(requests), 0), COALESCE(SUM(tokens), 0)
             FROM daily_usage WHERE provider = ?1 AND date >= ?2 AND date <= ?3",
            params![provider, from, to],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?.max(0) as u64,
                    row.get::<_, i64>(1)?.max(0) as u64,
                ))
            },
        )
    }

    /// Snapshot points for `provider` that carry a `total_usage`, ascending by time.
    pub fn usage_points(
        &self,
        provider: &str,
    ) -> Result<Vec<(DateTime<Utc>, f64)>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT fetched_at, payload FROM snapshots
             WHERE provider = ?1 AND outcome = 'ok' AND payload IS NOT NULL
             ORDER BY fetched_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![provider], |row| {
            let fetched_at: String = row.get(0)?;
            let payload: String = row.get(1)?;
            Ok((fetched_at, payload))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (fetched_at, payload) = row?;
            let Ok(at) = DateTime::parse_from_rfc3339(&fetched_at) else {
                continue;
            };
            let Ok(values) = serde_json::from_str::<ProviderValues>(&payload) else {
                continue;
            };
            if let Some(total) = values.total_usage {
                out.push((at.with_timezone(&Utc), total));
            }
        }
        Ok(out)
    }

    /// Idempotently store phone-uploaded health measurements keyed by (kind, client_id).
    pub fn upsert_health_measurements(
        &self,
        kind: &str,
        items: &[NewHealthMeasurement],
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        upsert_health_tx(&tx, kind, items)?;
        tx.commit()
    }

    /// Atomically store uploaded measurements, remove deleted sample ids and record the
    /// upload time. Returns the number of removed rows (missing ids count as 0).
    pub fn apply_health_upload(
        &self,
        kind: &str,
        items: &[NewHealthMeasurement],
        deleted_ids: &[String],
        replace: Option<&crate::health::Replace>,
        at: DateTime<Utc>,
    ) -> Result<usize, rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        if let Some(replace) = replace {
            let mut stmt = tx.prepare(
                "DELETE FROM health_measurements
                 WHERE kind = ?1 AND metric = ?2 AND measured_at >= ?3",
            )?;
            for metric in &replace.metrics {
                stmt.execute(params![kind, metric, replace.from.to_rfc3339()])?;
            }
        }
        upsert_health_tx(&tx, kind, items)?;
        let mut deleted = 0;
        {
            let mut stmt =
                tx.prepare("DELETE FROM health_measurements WHERE kind = ?1 AND client_id = ?2")?;
            for id in deleted_ids {
                deleted += stmt.execute(params![kind, id])?;
            }
        }
        tx.execute(
            "INSERT INTO uploads (kind, last_uploaded_at) VALUES (?1, ?2)
             ON CONFLICT(kind) DO UPDATE SET last_uploaded_at = excluded.last_uploaded_at",
            params![kind, at.to_rfc3339()],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Record the time of the last accepted upload batch for `kind`.
    pub fn touch_upload(&self, kind: &str, at: DateTime<Utc>) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO uploads (kind, last_uploaded_at) VALUES (?1, ?2)
             ON CONFLICT(kind) DO UPDATE SET last_uploaded_at = excluded.last_uploaded_at",
            params![kind, at.to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn last_upload(&self, kind: &str) -> Result<Option<DateTime<Utc>>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare("SELECT last_uploaded_at FROM uploads WHERE kind = ?1")?;
        let mut rows = stmt.query_map(params![kind], |row| row.get::<_, String>(0))?;
        match rows.next().transpose()? {
            Some(text) => Ok(DateTime::parse_from_rfc3339(&text)
                .ok()
                .map(|d| d.with_timezone(&Utc))),
            None => Ok(None),
        }
    }

    /// All measurements of one metric for a kind, oldest first.
    pub fn health_measurements(
        &self,
        kind: &str,
        metric: &str,
    ) -> Result<Vec<HealthMeasurement>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT client_id, metric, value, unit, measured_at
             FROM health_measurements
             WHERE kind = ?1 AND metric = ?2
             ORDER BY measured_at ASC, client_id ASC",
        )?;
        let rows = stmt.query_map(params![kind, metric], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (client_id, metric, value, unit, measured_at) = row?;
            if let Ok(at) = DateTime::parse_from_rfc3339(&measured_at) {
                out.push(HealthMeasurement {
                    client_id,
                    metric,
                    value,
                    unit,
                    measured_at: at.with_timezone(&Utc),
                });
            }
        }
        Ok(out)
    }
}

fn upsert_health_tx(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    items: &[NewHealthMeasurement],
) -> Result<(), rusqlite::Error> {
    let mut stmt = tx.prepare(
        "INSERT INTO health_measurements
             (kind, client_id, metric, value, unit, measured_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(kind, client_id) DO UPDATE SET
             metric = excluded.metric,
             value = excluded.value,
             unit = excluded.unit,
             measured_at = excluded.measured_at",
    )?;
    for item in items {
        stmt.execute(params![
            kind,
            item.client_id,
            item.metric,
            item.value,
            item.unit,
            item.measured_at.to_rfc3339(),
        ])?;
    }
    Ok(())
}

fn row_from_sql(row: &rusqlite::Row<'_>) -> Result<SnapshotRow, rusqlite::Error> {
    let fetched_at: String = row.get(2)?;
    let payload: Option<String> = row.get(5)?;
    let parsed_at = DateTime::parse_from_rfc3339(&fetched_at)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| DateTime::<Utc>::UNIX_EPOCH);
    let values = payload.and_then(|p| serde_json::from_str::<ProviderValues>(&p).ok());
    Ok(SnapshotRow {
        id: row.get(0)?,
        provider: row.get(1)?,
        fetched_at: parsed_at,
        outcome: row.get(3)?,
        error: row.get(4)?,
        values,
    })
}
