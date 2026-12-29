//! Storage for T3 Code token usage pushed by developer machines.
//!
//! Each machine replaces its own rows for the uploaded day range, so re-sending a
//! range never double counts and other machines stay untouched.

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};

use crate::store::Store;
use crate::t3_usage::T3Bucket;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS t3_usage_buckets (
    machine TEXT NOT NULL,
    day TEXT NOT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    uncached_input_tokens INTEGER NOT NULL,
    cached_input_tokens INTEGER NOT NULL,
    cache_creation_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    reasoning_tokens INTEGER NOT NULL,
    cost_usd REAL NOT NULL,
    unpriced_tokens INTEGER NOT NULL,
    estimated_cost_usd REAL,
    litellm_spend_usd REAL,
    PRIMARY KEY (machine, day, provider, model)
);
CREATE INDEX IF NOT EXISTS idx_t3_usage_buckets_day
    ON t3_usage_buckets (day);
CREATE TABLE IF NOT EXISTS t3_usage_machines (
    machine TEXT PRIMARY KEY,
    last_uploaded_at TEXT NOT NULL
);
"#;

#[derive(Debug, Clone)]
pub struct T3UsageRow {
    pub day: String,
    pub provider: String,
    pub model: String,
    pub uncached_input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub litellm_spend_usd: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct T3MachineRecord {
    pub name: String,
    pub last_uploaded_at: String,
}

/// Add the columns that databases from before the LiteLLM costs lack.
pub(crate) fn migrate(conn: &Connection) -> Result<(), rusqlite::Error> {
    for (table, column) in [
        ("t3_usage_buckets", "estimated_cost_usd"),
        ("t3_usage_buckets", "litellm_spend_usd"),
        ("hermes_usage_buckets", "litellm_spend_usd"),
    ] {
        let present = conn
            .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
            .exists([table, column])?;
        if !present {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} REAL"))?;
        }
    }
    Ok(())
}

impl Store {
    /// Replace all rows of `machine` in the inclusive day range and record the upload.
    pub fn replace_t3_usage(
        &self,
        machine: &str,
        since_day: &str,
        until_day: &str,
        buckets: &[T3Bucket],
        at: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM t3_usage_buckets
             WHERE machine = ?1 AND day >= ?2 AND day <= ?3",
            params![machine, since_day, until_day],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO t3_usage_buckets
                     (machine, day, provider, model, uncached_input_tokens,
                      cached_input_tokens, cache_creation_tokens, output_tokens,
                      reasoning_tokens, cost_usd, unpriced_tokens, estimated_cost_usd,
                      litellm_spend_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?;
            for bucket in buckets {
                stmt.execute(params![
                    machine,
                    bucket.day,
                    bucket.provider,
                    bucket.model,
                    bucket.uncached_input_tokens as i64,
                    bucket.cached_input_tokens as i64,
                    bucket.cache_creation_tokens as i64,
                    bucket.output_tokens as i64,
                    bucket.reasoning_tokens as i64,
                    bucket.cost_usd,
                    bucket.unpriced_tokens as i64,
                    bucket.estimated_cost_usd,
                    bucket.litellm_spend_usd,
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO t3_usage_machines (machine, last_uploaded_at)
             VALUES (?1, ?2)
             ON CONFLICT(machine) DO UPDATE SET
                 last_uploaded_at = excluded.last_uploaded_at",
            params![machine, at.to_rfc3339()],
        )?;
        tx.commit()
    }

    /// All stored buckets in the inclusive day range, across all machines.
    pub fn t3_usage_rows(
        &self,
        from_day: &str,
        to_day: &str,
    ) -> Result<Vec<T3UsageRow>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT day, provider, model, uncached_input_tokens, cached_input_tokens,
                    cache_creation_tokens, output_tokens, reasoning_tokens, cost_usd,
                    unpriced_tokens, estimated_cost_usd, litellm_spend_usd
             FROM t3_usage_buckets
             WHERE day >= ?1 AND day <= ?2
             ORDER BY day, provider, model",
        )?;
        let rows = stmt.query_map(params![from_day, to_day], |row| {
            Ok(T3UsageRow {
                day: row.get(0)?,
                provider: row.get(1)?,
                model: row.get(2)?,
                uncached_input_tokens: nonneg(row.get::<_, i64>(3)?),
                cached_input_tokens: nonneg(row.get::<_, i64>(4)?),
                cache_creation_tokens: nonneg(row.get::<_, i64>(5)?),
                output_tokens: nonneg(row.get::<_, i64>(6)?),
                reasoning_tokens: nonneg(row.get::<_, i64>(7)?),
                cost_usd: row.get::<_, f64>(8)?.max(0.0),
                unpriced_tokens: nonneg(row.get::<_, i64>(9)?),
                estimated_cost_usd: row.get(10)?,
                litellm_spend_usd: row.get(11)?,
            })
        })?;
        rows.collect()
    }

    /// Every machine that has ever uploaded, sorted by name.
    pub fn t3_usage_machines(&self) -> Result<Vec<T3MachineRecord>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn
            .prepare("SELECT machine, last_uploaded_at FROM t3_usage_machines ORDER BY machine")?;
        let rows = stmt.query_map([], |row| {
            Ok(T3MachineRecord {
                name: row.get(0)?,
                last_uploaded_at: row.get(1)?,
            })
        })?;
        rows.collect()
    }
}

fn nonneg(value: i64) -> u64 {
    value.max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_adds_the_cost_columns_once_and_keeps_rows() {
        let conn = Connection::open_in_memory().unwrap();
        let old = |schema: &str| {
            schema.replace(
                "    estimated_cost_usd REAL,\n    litellm_spend_usd REAL,\n",
                "",
            )
        };
        conn.execute_batch(&old(SCHEMA)).unwrap();
        conn.execute_batch(
            &crate::hermes_usage_store::SCHEMA.replace("    litellm_spend_usd REAL,\n", ""),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO t3_usage_buckets VALUES ('m','2030-01-01','p','x',1,0,0,0,0,0.5,0)",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let row: (f64, Option<f64>, Option<f64>) = conn
            .query_row(
                "SELECT cost_usd, estimated_cost_usd, litellm_spend_usd FROM t3_usage_buckets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(row, (0.5, None, None));
        conn.prepare("SELECT litellm_spend_usd FROM hermes_usage_buckets")
            .unwrap();
    }
}
