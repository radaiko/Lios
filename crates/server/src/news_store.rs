//! News tables. `news_seen` is what makes an article new only once; it is never cleared.
//! `news_items` holds what is listed: title, link, a short snippet and the verdict, never
//! the article text.
//!
//! Timestamps are Unix milliseconds.

use chrono::{DateTime, Utc};
use lios_connectors::news::{canonical_url, FeedDocument, FeedEntry};
use rusqlite::{params, params_from_iter, OptionalExtension};

use crate::news_rank::Verdict;
use crate::store::Store;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS news_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    feed TEXT NOT NULL,
    guid TEXT,
    title TEXT NOT NULL,
    url TEXT NOT NULL,
    source TEXT NOT NULL,
    published_at INTEGER,
    snippet TEXT NOT NULL,
    first_seen_at INTEGER NOT NULL,
    seen_at INTEGER,
    verdict INTEGER,
    score INTEGER,
    reason TEXT,
    prompt_version TEXT,
    model TEXT,
    rank_attempts INTEGER NOT NULL DEFAULT 0,
    rerank INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS news_seen (
    key TEXT PRIMARY KEY,
    first_seen_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS news_feeds (
    url TEXT PRIMARY KEY,
    etag TEXT,
    last_modified TEXT,
    baselined_at INTEGER,
    last_attempt_at INTEGER,
    last_success_at INTEGER,
    error TEXT,
    skipped INTEGER NOT NULL DEFAULT 0
);
"#;

#[derive(Debug, Clone, Default)]
pub struct FeedState {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub baselined_at: Option<DateTime<Utc>>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    /// Articles beyond the cap at the last fetch that had new ones.
    pub skipped: u64,
}

/// What one fetched document adds.
pub struct FeedUpdate<'a> {
    pub url: &'a str,
    pub source: &'a str,
    pub document: &'a FeedDocument,
    /// Most new articles taken from one fetch.
    pub cap: usize,
}

#[derive(Debug, Clone)]
pub struct NewsItem {
    pub id: i64,
    pub feed: String,
    pub title: String,
    pub url: String,
    pub source: String,
    pub published_at: Option<DateTime<Utc>>,
    pub snippet: String,
    pub first_seen_at: DateTime<Utc>,
    pub seen: bool,
    pub keep: Option<bool>,
    pub score: Option<u8>,
    pub reason: Option<String>,
    pub prompt_version: Option<String>,
}

const COLUMNS: &str = "id, feed, title, url, source, published_at, snippet, first_seen_at, \
     seen_at IS NOT NULL, verdict, score, reason, prompt_version";

fn time(millis: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(millis).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn item(row: &rusqlite::Row<'_>) -> Result<NewsItem, rusqlite::Error> {
    Ok(NewsItem {
        id: row.get(0)?,
        feed: row.get(1)?,
        title: row.get(2)?,
        url: row.get(3)?,
        source: row.get(4)?,
        published_at: row.get::<_, Option<i64>>(5)?.map(time),
        snippet: row.get(6)?,
        first_seen_at: time(row.get(7)?),
        seen: row.get(8)?,
        keep: row.get(9)?,
        score: row.get(10)?,
        reason: row.get(11)?,
        prompt_version: row.get(12)?,
    })
}

/// `?,?,?` for the configured feeds. SQLite accepts an empty list.
fn marks(feeds: &[String]) -> String {
    vec!["?"; feeds.len()].join(",")
}

/// The GUID is only unique within its feed; the address is the same article anywhere.
fn keys(feed: &str, entry: &FeedEntry) -> Vec<String> {
    let guid = entry.guid.as_ref().map(|g| format!("guid:{feed} {g}"));
    let url = canonical_url(&entry.url).map(|u| format!("url:{u}"));
    guid.into_iter().chain(url).collect()
}

impl Store {
    pub fn news_feed(&self, url: &str) -> Result<FeedState, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let row = conn
            .query_row(
                "SELECT etag, last_modified, baselined_at, last_attempt_at, last_success_at,
                        error, skipped FROM news_feeds WHERE url = ?1",
                params![url],
                |row| {
                    let at = |i| Ok::<_, rusqlite::Error>(row.get::<_, Option<i64>>(i)?.map(time));
                    Ok(FeedState {
                        etag: row.get(0)?,
                        last_modified: row.get(1)?,
                        baselined_at: at(2)?,
                        last_attempt_at: at(3)?,
                        last_success_at: at(4)?,
                        error: row.get(5)?,
                        skipped: row.get(6)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    pub fn news_feed_failed(
        &self,
        url: &str,
        at: DateTime<Utc>,
        error: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO news_feeds (url, last_attempt_at, error) VALUES (?1, ?2, ?3)
             ON CONFLICT(url) DO UPDATE SET last_attempt_at = ?2, error = ?3",
            params![url, at.timestamp_millis(), error],
        )?;
        Ok(())
    }

    /// The server answered "not modified".
    pub fn news_feed_unchanged(&self, url: &str, at: DateTime<Utc>) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE news_feeds SET last_attempt_at = ?2, last_success_at = ?2, error = NULL
             WHERE url = ?1",
            params![url, at.timestamp_millis()],
        )?;
        Ok(())
    }

    /// Store a fetched document and its validators in one step. The first one of a feed is
    /// its baseline: everything in it counts as seen and nothing is listed. `wanted` is the
    /// feed's word filter. Returns the number of new items listed.
    pub fn apply_news_feed(
        &self,
        update: &FeedUpdate<'_>,
        wanted: impl Fn(&FeedEntry) -> bool,
        now: DateTime<Utc>,
    ) -> Result<usize, rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let now_ms = now.timestamp_millis();
        let baselined: bool = tx
            .query_row(
                "SELECT baselined_at IS NOT NULL FROM news_feeds WHERE url = ?1",
                params![update.url],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        let mut fresh = Vec::new();
        {
            let mut known = tx.prepare("SELECT 1 FROM news_seen WHERE key = ?1")?;
            let mut remember =
                tx.prepare("INSERT OR IGNORE INTO news_seen (key, first_seen_at) VALUES (?1, ?2)")?;
            for entry in &update.document.entries {
                let keys = keys(update.url, entry);
                let mut seen = false;
                for key in &keys {
                    seen |= known.exists(params![key])?;
                }
                // Also for a known article, so that a new GUID or address is recognized later.
                for key in &keys {
                    remember.execute(params![key, now_ms])?;
                }
                if !seen && baselined && wanted(entry) {
                    fresh.push(entry);
                }
            }
        }
        // Newest first for the cap, whatever order the feed uses.
        fresh.sort_by_key(|e| std::cmp::Reverse(e.published));
        let skipped = fresh.len().saturating_sub(update.cap);
        fresh.truncate(update.cap);
        {
            let mut insert = tx.prepare(
                "INSERT INTO news_items (feed, guid, title, url, source, published_at,
                     snippet, first_seen_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            // Oldest first, so that a higher id is a newer article.
            for entry in fresh.iter().rev() {
                insert.execute(params![
                    update.url,
                    entry.guid,
                    entry.title,
                    entry.url,
                    update.source,
                    // A date in the future would stay on top for good.
                    entry.published.map(|t| t.min(now).timestamp_millis()),
                    entry.snippet,
                    now_ms,
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO news_feeds (url, etag, last_modified, baselined_at, last_attempt_at,
                 last_success_at, skipped) VALUES (?1, ?2, ?3, ?4, ?4, ?4, ?5)
             ON CONFLICT(url) DO UPDATE SET etag = ?2, last_modified = ?3,
                 baselined_at = COALESCE(baselined_at, ?4), last_attempt_at = ?4,
                 last_success_at = ?4, error = NULL,
                 skipped = CASE WHEN ?6 THEN ?5 ELSE skipped END",
            params![
                update.url,
                update.document.etag,
                update.document.last_modified,
                now_ms,
                skipped as i64,
                !fresh.is_empty(),
            ],
        )?;
        tx.commit()?;
        Ok(fresh.len())
    }

    /// Drop the state of feeds no longer configured, so that adding one again starts over
    /// with a baseline. Their items stay stored.
    pub fn prune_news_feeds(&self, feeds: &[String]) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            &format!("DELETE FROM news_feeds WHERE url NOT IN ({})", marks(feeds)),
            params_from_iter(feeds),
        )?;
        Ok(())
    }

    /// Items of the configured feeds, newest first. With `dropped_last`, those the model
    /// said no to come after all others.
    pub fn news_items(
        &self,
        feeds: &[String],
        dropped_last: bool,
        kept_only: bool,
        limit: u32,
    ) -> Result<Vec<NewsItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let kept = if kept_only {
            "AND COALESCE(verdict, 1) = 1"
        } else {
            ""
        };
        let dropped = if dropped_last {
            "COALESCE(verdict, 1) = 0,"
        } else {
            ""
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM news_items WHERE feed IN ({}) {kept}
             ORDER BY {dropped} COALESCE(published_at, first_seen_at) DESC, id DESC
             LIMIT {limit}",
            marks(feeds)
        ))?;
        let rows = stmt.query_map(params_from_iter(feeds), item)?;
        rows.collect()
    }

    pub fn news_unread(&self, feeds: &[String], kept_only: bool) -> Result<u64, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let kept = if kept_only {
            "AND COALESCE(verdict, 1) = 1"
        } else {
            ""
        };
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM news_items WHERE seen_at IS NULL AND feed IN ({}) {kept}",
                marks(feeds)
            ),
            params_from_iter(feeds),
            |row| row.get(0),
        )
    }

    pub fn mark_news_seen(&self, ids: &[i64], at: DateTime<Utc>) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt =
            conn.prepare("UPDATE news_items SET seen_at = COALESCE(seen_at, ?2) WHERE id = ?1")?;
        let mut found = 0;
        for id in ids {
            found += stmt.execute(params![id, at.timestamp_millis()])?;
        }
        Ok(found)
    }

    /// Items waiting for the model: never judged, or asked to be judged again. Those a
    /// call already failed for come last, so they cannot hold back the others.
    pub fn news_to_rank(
        &self,
        feeds: &[String],
        limit: u32,
    ) -> Result<Vec<NewsItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM news_items
             WHERE (verdict IS NULL OR rerank = 1) AND feed IN ({})
             ORDER BY rank_attempts, id DESC LIMIT {limit}",
            marks(feeds)
        ))?;
        let rows = stmt.query_map(params_from_iter(feeds), item)?;
        rows.collect()
    }

    pub fn news_pending(&self, feeds: &[String]) -> Result<u64, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM news_items
                 WHERE (verdict IS NULL OR rerank = 1) AND feed IN ({})",
                marks(feeds)
            ),
            params_from_iter(feeds),
            |row| row.get(0),
        )
    }

    pub fn set_news_verdict(
        &self,
        verdict: &Verdict,
        prompt_version: &str,
        model: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE news_items SET verdict = ?2, score = ?3, reason = ?4, prompt_version = ?5,
                 model = ?6, rerank = 0, rank_attempts = 0 WHERE id = ?1",
            params![
                verdict.id,
                verdict.keep,
                verdict.score,
                verdict.reason,
                prompt_version,
                model
            ],
        )?;
        Ok(())
    }

    pub fn count_news_attempt(&self, id: i64) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE news_items SET rank_attempts = rank_attempts + 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Verdicts given under another prompt that are not queued to be replaced.
    pub fn news_stale(&self, feeds: &[String], version: &str) -> Result<u64, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM news_items WHERE verdict IS NOT NULL AND rerank = 0
                 AND prompt_version != ? AND feed IN ({})",
                marks(feeds)
            ),
            params_from_iter(std::iter::once(version).chain(feeds.iter().map(String::as_str))),
            |row| row.get(0),
        )
    }

    /// Queue the stale verdicts to be judged again. They stay until replaced.
    pub fn queue_news_rerank(
        &self,
        feeds: &[String],
        version: &str,
    ) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            &format!(
                "UPDATE news_items SET rerank = 1 WHERE verdict IS NOT NULL
                 AND prompt_version != ? AND feed IN ({})",
                marks(feeds)
            ),
            params_from_iter(std::iter::once(version).chain(feeds.iter().map(String::as_str))),
        )
    }
}
