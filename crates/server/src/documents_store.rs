//! Document tables. `documents` holds what is listed: what was added after the first
//! read, with a short snippet and the verdict, never the text. `documents_known` holds
//! the ids that make a document new only once; documents there before Lios looked are
//! only in it. `documents_daily` keeps counts per day for the recap.
//!
//! Timestamps are Unix milliseconds.

use chrono::{DateTime, NaiveDate, Utc};
use lios_connectors::paperless::Document;
use rusqlite::{params, OptionalExtension};

use crate::documents_judge::Verdict;
use crate::store::Store;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS documents (
    id INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    correspondent TEXT,
    document_type TEXT,
    tags TEXT NOT NULL,
    created TEXT,
    added_at INTEGER NOT NULL,
    snippet TEXT NOT NULL DEFAULT '',
    needs_action INTEGER,
    reason TEXT,
    actions TEXT,
    prompt_version TEXT,
    model TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    first_seen_at INTEGER NOT NULL,
    seen_at INTEGER
);
CREATE TABLE IF NOT EXISTS documents_known (
    id INTEGER PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS documents_sync (
    one INTEGER PRIMARY KEY CHECK (one = 1),
    source TEXT,
    cursor INTEGER,
    last_attempt_at INTEGER,
    last_success_at INTEGER,
    error_kind TEXT,
    error TEXT
);
CREATE TABLE IF NOT EXISTS documents_daily (
    date TEXT PRIMARY KEY,
    new INTEGER NOT NULL DEFAULT 0,
    needs_action INTEGER NOT NULL DEFAULT 0
);
"#;

#[derive(Debug, Clone, Default)]
pub struct DocumentSync {
    /// Which server the stored documents are from (a hash of its address).
    pub source: Option<String>,
    /// The newest `added` time read; `None` until the baseline is taken.
    pub cursor: Option<DateTime<Utc>>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DocumentItem {
    pub id: i64,
    pub title: String,
    pub correspondent: Option<String>,
    pub document_type: Option<String>,
    pub tags: Vec<String>,
    pub created: Option<String>,
    pub added_at: DateTime<Utc>,
    pub snippet: String,
    /// `None` while unclassified.
    pub needs_action: Option<bool>,
    pub reason: Option<String>,
    pub actions: Vec<String>,
    pub seen: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DocumentCounts {
    /// Listed and not opened.
    pub new: u64,
    pub needs_action: u64,
    /// New and without a verdict.
    pub unclassified: u64,
}

const COLUMNS: &str = "id, title, correspondent, document_type, tags, created, added_at, snippet, \
     needs_action, reason, actions, seen_at IS NOT NULL";

fn time(millis: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(millis).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn list(json: Option<String>) -> Vec<String> {
    json.and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

fn item(row: &rusqlite::Row<'_>) -> Result<DocumentItem, rusqlite::Error> {
    Ok(DocumentItem {
        id: row.get(0)?,
        title: row.get(1)?,
        correspondent: row.get(2)?,
        document_type: row.get(3)?,
        tags: list(row.get(4)?),
        created: row.get(5)?,
        added_at: time(row.get(6)?),
        snippet: row.get(7)?,
        needs_action: row.get(8)?,
        reason: row.get(9)?,
        actions: list(row.get(10)?),
        seen: row.get(11)?,
    })
}

fn json_list(values: &[String]) -> String {
    serde_json::to_string(values).unwrap_or_else(|_| "[]".to_string())
}

impl Store {
    pub fn document_sync(&self) -> Result<DocumentSync, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let row = conn
            .query_row(
                "SELECT source, cursor, last_attempt_at, last_success_at, error_kind, error
                 FROM documents_sync",
                [],
                |row| {
                    let at = |i| Ok::<_, rusqlite::Error>(row.get::<_, Option<i64>>(i)?.map(time));
                    Ok(DocumentSync {
                        source: row.get(0)?,
                        cursor: at(1)?,
                        last_attempt_at: at(2)?,
                        last_success_at: at(3)?,
                        error_kind: row.get(4)?,
                        error: row.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    /// Point the tables at this server. Ids of another one mean other documents, so what
    /// was read from it is dropped and the next read is a baseline again. The counts per
    /// day stay.
    pub fn use_document_source(&self, source: &str) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let current: Option<String> = tx
            .query_row("SELECT source FROM documents_sync", [], |row| row.get(0))
            .optional()?
            .flatten();
        if current.as_deref() != Some(source) {
            tx.execute("DELETE FROM documents", [])?;
            tx.execute("DELETE FROM documents_known", [])?;
            tx.execute("DELETE FROM documents_sync", [])?;
            tx.execute(
                "INSERT INTO documents_sync (one, source) VALUES (1, ?1)",
                params![source],
            )?;
        }
        tx.commit()
    }

    /// Store one complete read in one step. A baseline only records the ids; otherwise
    /// unknown documents are listed and counted for `day`. Returns how many were listed.
    pub fn apply_documents(
        &self,
        documents: &[Document],
        baseline: bool,
        cursor: DateTime<Utc>,
        now: DateTime<Utc>,
        day: NaiveDate,
    ) -> Result<u64, rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let mut new = 0;
        {
            let mut known = tx.prepare("INSERT OR IGNORE INTO documents_known (id) VALUES (?1)")?;
            let mut insert = tx.prepare(
                "INSERT OR REPLACE INTO documents (id, title, correspondent, document_type, tags,
                     created, added_at, first_seen_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for d in documents {
                if known.execute(params![d.id])? == 0 || baseline {
                    continue;
                }
                insert.execute(params![
                    d.id,
                    d.title,
                    d.correspondent,
                    d.document_type,
                    json_list(&d.tags),
                    d.created,
                    d.added.timestamp_millis(),
                    now.timestamp_millis(),
                ])?;
                new += 1;
            }
        }
        if new > 0 {
            tx.execute(
                "INSERT INTO documents_daily (date, new) VALUES (?1, ?2)
                 ON CONFLICT(date) DO UPDATE SET new = new + ?2",
                params![day.to_string(), new as i64],
            )?;
        }
        tx.execute(
            "UPDATE documents_sync SET cursor = ?1, last_attempt_at = ?2, last_success_at = ?2,
                 error_kind = NULL, error = NULL",
            params![cursor.timestamp_millis(), now.timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(new)
    }

    pub fn documents_failed(
        &self,
        at: DateTime<Utc>,
        kind: &str,
        error: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE documents_sync SET last_attempt_at = ?1, error_kind = ?2, error = ?3",
            params![at.timestamp_millis(), kind, error],
        )?;
        Ok(())
    }

    /// Newest added first: the newest `limit`, and beyond them every one not opened or
    /// opened since `recent`, so that all that is counted can be reached.
    pub fn documents(
        &self,
        limit: u32,
        recent: DateTime<Utc>,
    ) -> Result<Vec<DocumentItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM documents
             WHERE seen_at IS NULL OR seen_at >= ?2 OR id IN
                 (SELECT id FROM documents ORDER BY added_at DESC, id DESC LIMIT ?1)
             ORDER BY added_at DESC, id DESC"
        ))?;
        let rows = stmt.query_map(params![limit, recent.timestamp_millis()], item)?;
        rows.collect()
    }

    pub fn document_counts(&self) -> Result<DocumentCounts, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            "SELECT COUNT(*), COUNT(CASE WHEN needs_action = 1 THEN 1 END),
                    COUNT(CASE WHEN needs_action IS NULL THEN 1 END)
             FROM documents WHERE seen_at IS NULL",
            [],
            |row| {
                Ok(DocumentCounts {
                    new: row.get(0)?,
                    needs_action: row.get(1)?,
                    unclassified: row.get(2)?,
                })
            },
        )
    }

    pub fn mark_documents_seen(
        &self,
        ids: &[i64],
        at: DateTime<Utc>,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("UPDATE documents SET seen_at = COALESCE(seen_at, ?2) WHERE id = ?1")?;
        let mut found = 0;
        for id in ids {
            found += stmt.execute(params![id, at.timestamp_millis()])?;
        }
        Ok(found)
    }

    /// Documents without a verdict, those a call already failed for last.
    pub fn documents_to_judge(&self, limit: u32) -> Result<Vec<DocumentItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM documents WHERE needs_action IS NULL
             ORDER BY attempts, added_at DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![limit], item)?;
        rows.collect()
    }

    pub fn documents_pending(&self) -> Result<u64, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            "SELECT COUNT(*) FROM documents WHERE needs_action IS NULL",
            [],
            |row| row.get(0),
        )
    }

    pub fn set_document_snippet(&self, id: i64, snippet: &str) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE documents SET snippet = ?2 WHERE id = ?1",
            params![id, snippet],
        )?;
        Ok(())
    }

    /// The first verdict of a document; one needing action is counted for the day the
    /// document was first listed, `day` of its `first_seen_at`.
    pub fn set_document_verdict(
        &self,
        id: i64,
        verdict: &Verdict,
        prompt_version: &str,
        model: &str,
        day: impl Fn(DateTime<Utc>) -> NaiveDate,
    ) -> Result<(), rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let first_seen: Option<i64> = tx
            .query_row(
                "SELECT first_seen_at FROM documents WHERE id = ?1 AND needs_action IS NULL",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(first_seen) = first_seen else {
            return Ok(());
        };
        tx.execute(
            "UPDATE documents SET needs_action = ?2, reason = ?3, actions = ?4,
                 prompt_version = ?5, model = ?6 WHERE id = ?1",
            params![
                id,
                verdict.needs_action,
                verdict.reason,
                json_list(&verdict.actions),
                prompt_version,
                model
            ],
        )?;
        if verdict.needs_action {
            tx.execute(
                "INSERT INTO documents_daily (date, needs_action) VALUES (?1, 1)
                 ON CONFLICT(date) DO UPDATE SET needs_action = needs_action + 1",
                params![day(time(first_seen)).to_string()],
            )?;
        }
        tx.commit()
    }

    pub fn count_document_attempt(&self, id: i64) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE documents SET attempts = attempts + 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// `(date, new, needs_action)` per day, oldest first, for the recap.
    pub fn document_daily(&self) -> Result<Vec<(String, u64, u64)>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT date, new, needs_action FROM documents_daily ORDER BY date")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect()
    }
}
