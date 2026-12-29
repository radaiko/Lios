//! Storage for Hermes Agent token usage pushed by the Hermes hosts.
//!
//! Like T3 usage, each machine replaces its own rows for the uploaded day range.

use chrono::{DateTime, Utc};
use rusqlite::params;

use crate::hermes_usage::HermesBucket;
use crate::store::Store;
use crate::t3_usage_store::{T3MachineRecord, T3UsageRow};

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS hermes_usage_buckets (
    machine TEXT NOT NULL,
    day TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    cost_status TEXT NOT NULL,
    cost_source TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cache_read_tokens INTEGER NOT NULL,
    cache_write_tokens INTEGER NOT NULL,
    reasoning_tokens INTEGER NOT NULL,
    cost_usd REAL NOT NULL,
    unpriced_tokens INTEGER NOT NULL,
    estimated_cost_usd REAL,
    litellm_spend_usd REAL,
    PRIMARY KEY (machine, day, provider, model, cost_status, cost_source)
);
CREATE INDEX IF NOT EXISTS idx_hermes_usage_buckets_day
    ON hermes_usage_buckets (day);
CREATE TABLE IF NOT EXISTS hermes_usage_machines (
    machine TEXT PRIMARY KEY,
    last_uploaded_at TEXT NOT NULL
);
"#;

impl Store {
    /// Replace all rows of `machine` in the inclusive day range and record the upload.
    /// `cost_usd` is what Hermes reported, `estimated_cost_usd` what LiteLLM rates give,
    /// `litellm_spend_usd` what LiteLLM says was spent.
    pub fn replace_hermes_usage(
        &self,
        machine: &str,
        since_day: &str,
        until_day: &str,
        buckets: &[HermesBucket],
        at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM hermes_usage_buckets
             WHERE machine = ?1 AND day >= ?2 AND day <= ?3",
            params![machine, since_day, until_day],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO hermes_usage_buckets
                     (machine, day, provider, model, cost_status, cost_source,
                      input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                      reasoning_tokens, cost_usd, unpriced_tokens, estimated_cost_usd,
                      litellm_spend_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            )?;
            for bucket in buckets {
                let unpriced = if bucket.has_trusted_cost() {
                    0
                } else {
                    bucket.tokens()
                };
                stmt.execute(params![
                    machine,
                    bucket.day,
                    bucket.provider,
                    bucket.model,
                    bucket.cost_status,
                    bucket.cost_source,
                    stored(bucket.input_tokens),
                    stored(bucket.output_tokens),
                    stored(bucket.cache_read_tokens),
                    stored(bucket.cache_write_tokens),
                    stored(bucket.reasoning_tokens),
                    bucket.reported_cost_usd(),
                    stored(unpriced),
                    bucket.litellm_cost_usd,
                    bucket.litellm_spend_usd,
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO hermes_usage_machines (machine, last_uploaded_at)
             VALUES (?1, ?2)
             ON CONFLICT(machine) DO UPDATE SET
                 last_uploaded_at = excluded.last_uploaded_at",
            params![machine, at.to_rfc3339()],
        )?;
        tx.commit()
    }

    /// All stored buckets in the inclusive day range, in the shape the T3 sums take.
    pub fn hermes_usage_rows(
        &self,
        from_day: &str,
        to_day: &str,
    ) -> Result<Vec<T3UsageRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT day, provider, model, input_tokens, cache_read_tokens,
                    cache_write_tokens, output_tokens, reasoning_tokens, cost_usd,
                    unpriced_tokens, estimated_cost_usd, litellm_spend_usd
             FROM hermes_usage_buckets
             WHERE day >= ?1 AND day <= ?2
             ORDER BY day, provider, model",
        )?;
        let count = |row: &rusqlite::Row, i| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
        let rows = stmt.query_map(params![from_day, to_day], |row| {
            Ok(T3UsageRow {
                day: row.get(0)?,
                provider: row.get(1)?,
                model: row.get(2)?,
                uncached_input_tokens: count(row, 3)?,
                cached_input_tokens: count(row, 4)?,
                cache_creation_tokens: count(row, 5)?,
                output_tokens: count(row, 6)?,
                reasoning_tokens: count(row, 7)?,
                cost_usd: row.get::<_, f64>(8)?.max(0.0),
                unpriced_tokens: count(row, 9)?,
                estimated_cost_usd: row.get(10)?,
                litellm_spend_usd: row.get(11)?,
            })
        })?;
        rows.collect()
    }

    /// Every machine that has ever uploaded, sorted by name.
    pub fn hermes_usage_machines(&self) -> Result<Vec<T3MachineRecord>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT machine, last_uploaded_at FROM hermes_usage_machines ORDER BY machine",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(T3MachineRecord {
                name: row.get(0)?,
                last_uploaded_at: row.get(1)?,
            })
        })?;
        rows.collect()
    }
}

/// SQLite integers are signed; a larger count is capped instead of wrapping.
fn stored(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
