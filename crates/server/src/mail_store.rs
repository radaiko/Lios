//! Mail tables. Unlike the snapshot history these rows are updated: read state, category
//! and the sync cursor change. Bodies, HTML and attachments are never stored.
//!
//! Timestamps are Unix milliseconds.

use chrono::{DateTime, Utc};
use rusqlite::{params, OptionalExtension, Row};

use crate::mail_classify::Bucket;
use crate::store::Store;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS mail_items (
    account TEXT NOT NULL,
    email_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    sender_name TEXT NOT NULL,
    -- Needed to apply the owner's corrections per sender; not returned by the API.
    sender_address TEXT NOT NULL,
    received_at INTEGER NOT NULL,
    fetched_at INTEGER NOT NULL,
    snippet TEXT,
    bucket TEXT,
    corrected INTEGER NOT NULL DEFAULT 0,
    classify_attempts INTEGER NOT NULL DEFAULT 0,
    read_state TEXT NOT NULL DEFAULT 'unread'
        CHECK (read_state IN ('unread', 'pending', 'read', 'failed')),
    PRIMARY KEY (account, email_id)
);
CREATE INDEX IF NOT EXISTS idx_mail_items_received ON mail_items (received_at);
CREATE TABLE IF NOT EXISTS mail_sync (
    account TEXT PRIMARY KEY,
    cursor INTEGER,
    last_attempt_at INTEGER,
    last_success_at INTEGER,
    error_kind TEXT,
    error TEXT
);
CREATE TABLE IF NOT EXISTS mail_corrections (
    sender_address TEXT PRIMARY KEY,
    bucket TEXT NOT NULL,
    corrected_at INTEGER NOT NULL
);
-- Archive and delete requests. A mail with one that is not failed is off the list; its
-- row stays, so that a later sync does not bring it back.
CREATE TABLE IF NOT EXISTS mail_actions (
    account TEXT NOT NULL,
    email_id TEXT NOT NULL,
    action TEXT NOT NULL CHECK (action IN ('archive', 'delete')),
    state TEXT NOT NULL CHECK (state IN ('pending', 'done', 'failed')),
    PRIMARY KEY (account, email_id)
);
CREATE TABLE IF NOT EXISTS mail_screen (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_opened_at INTEGER NOT NULL
);
"#;

#[derive(Debug, Clone)]
pub struct NewMail {
    pub email_id: String,
    pub subject: String,
    pub sender_name: String,
    pub sender_address: String,
    pub received_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct MailItem {
    pub account: String,
    pub email_id: String,
    pub subject: String,
    pub sender_name: String,
    pub sender_address: String,
    pub received_at: DateTime<Utc>,
    pub fetched_at: DateTime<Utc>,
    pub snippet: Option<String>,
    /// `None` is "unclassified".
    pub bucket: Option<Bucket>,
    pub corrected: bool,
    pub read_state: String,
    /// "archive" or "delete" when that was asked for and failed.
    pub failed_action: Option<String>,
}

/// Mails that were archived or deleted, or are about to be.
const GONE: &str = "EXISTS (SELECT 1 FROM mail_actions a WHERE a.account = mail_items.account \
     AND a.email_id = mail_items.email_id AND a.state != 'failed')";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailAction {
    Archive,
    Delete,
}

impl MailAction {
    pub fn as_str(self) -> &'static str {
        match self {
            MailAction::Archive => "archive",
            MailAction::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MailSync {
    pub cursor: Option<DateTime<Utc>>,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

const ITEM_COLUMNS: &str = "account, email_id, subject, sender_name, sender_address, \
     received_at, fetched_at, snippet, bucket, corrected, read_state, \
     (SELECT a.action FROM mail_actions a WHERE a.account = mail_items.account \
      AND a.email_id = mail_items.email_id AND a.state = 'failed')";

fn time(millis: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(millis).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

fn item_from_row(row: &Row<'_>) -> Result<MailItem, rusqlite::Error> {
    let bucket: Option<String> = row.get(8)?;
    Ok(MailItem {
        account: row.get(0)?,
        email_id: row.get(1)?,
        subject: row.get(2)?,
        sender_name: row.get(3)?,
        sender_address: row.get(4)?,
        received_at: time(row.get(5)?),
        fetched_at: time(row.get(6)?),
        snippet: row.get(7)?,
        bucket: bucket.as_deref().and_then(Bucket::parse),
        corrected: row.get(9)?,
        read_state: row.get(10)?,
        failed_action: row.get(11)?,
    })
}

impl Store {
    /// Insert mails not yet stored for `account`; known ids are left untouched.
    pub fn insert_mails(
        &self,
        account: &str,
        mails: &[NewMail],
        fetched_at: DateTime<Utc>,
    ) -> Result<usize, rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let mut inserted = 0;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO mail_items (account, email_id, subject, sender_name,
                     sender_address, received_at, fetched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(account, email_id) DO NOTHING",
            )?;
            for mail in mails {
                inserted += stmt.execute(params![
                    account,
                    mail.email_id,
                    mail.subject,
                    mail.sender_name,
                    mail.sender_address,
                    mail.received_at.timestamp_millis(),
                    fetched_at.timestamp_millis(),
                ])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    pub fn mail_sync(&self, account: &str) -> Result<MailSync, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let row = conn
            .query_row(
                "SELECT cursor, last_attempt_at, last_success_at, error_kind, error
                 FROM mail_sync WHERE account = ?1",
                params![account],
                |row| {
                    Ok(MailSync {
                        cursor: row.get::<_, Option<i64>>(0)?.map(time),
                        last_attempt_at: row.get::<_, Option<i64>>(1)?.map(time),
                        last_success_at: row.get::<_, Option<i64>>(2)?.map(time),
                        error_kind: row.get(3)?,
                        error: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_default())
    }

    /// Move the cursor forward. Only call once everything before it is stored.
    pub fn advance_mail_cursor(
        &self,
        account: &str,
        cursor: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO mail_sync (account, cursor) VALUES (?1, ?2)
             ON CONFLICT(account) DO UPDATE SET
                 cursor = MAX(COALESCE(mail_sync.cursor, excluded.cursor), excluded.cursor)",
            params![account, cursor.timestamp_millis()],
        )?;
        Ok(())
    }

    /// Record a sync attempt. `error` is `(kind, reason)`; `None` means success.
    pub fn record_mail_attempt(
        &self,
        account: &str,
        at: DateTime<Utc>,
        error: Option<(&str, &str)>,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let success = error.is_none().then(|| at.timestamp_millis());
        conn.execute(
            "INSERT INTO mail_sync (account, last_attempt_at, last_success_at, error_kind, error)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account) DO UPDATE SET
                 last_attempt_at = excluded.last_attempt_at,
                 last_success_at =
                     COALESCE(excluded.last_success_at, mail_sync.last_success_at),
                 error_kind = excluded.error_kind,
                 error = excluded.error",
            params![
                account,
                at.timestamp_millis(),
                success,
                error.map(|e| e.0),
                error.map(|e| e.1),
            ],
        )?;
        Ok(())
    }

    pub fn mail_item(
        &self,
        account: &str,
        email_id: &str,
    ) -> Result<Option<MailItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.query_row(
            &format!("SELECT {ITEM_COLUMNS} FROM mail_items WHERE account = ?1 AND email_id = ?2"),
            params![account, email_id],
            item_from_row,
        )
        .optional()
    }

    /// Newest first.
    pub fn mail_items(&self, account: &str, limit: u32) -> Result<Vec<MailItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM mail_items WHERE account = ?1 AND NOT {GONE}
             ORDER BY received_at DESC, fetched_at DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![account, limit], item_from_row)?;
        rows.collect()
    }

    /// Mails first stored after `since` (all when `None`), counted per category.
    pub fn mail_counts(
        &self,
        account: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<(Option<Bucket>, u64)>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT bucket, COUNT(*) FROM mail_items
             WHERE account = ?1 AND fetched_at > ?2 AND NOT {GONE} GROUP BY bucket"
        ))?;
        let since = since.map_or(i64::MIN, |t| t.timestamp_millis());
        let rows = stmt.query_map(params![account, since], |row| {
            let bucket: Option<String> = row.get(0)?;
            let count: i64 = row.get(1)?;
            Ok((
                bucket.as_deref().and_then(Bucket::parse),
                count.max(0) as u64,
            ))
        })?;
        rows.collect()
    }

    /// Mails still lacking a snippet or a category, least attempted and newest first.
    pub fn mails_to_classify(
        &self,
        account: &str,
        need_bucket: bool,
        limit: u32,
    ) -> Result<Vec<MailItem>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLUMNS} FROM mail_items
             WHERE account = ?1 AND (snippet IS NULL OR (?2 AND bucket IS NULL))
                 AND NOT {GONE}
             ORDER BY classify_attempts, received_at DESC LIMIT ?3"
        ))?;
        let rows = stmt.query_map(params![account, need_bucket, limit], item_from_row)?;
        rows.collect()
    }

    pub fn set_mail_snippet(
        &self,
        account: &str,
        email_id: &str,
        snippet: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_items SET snippet = ?3 WHERE account = ?1 AND email_id = ?2",
            params![account, email_id, snippet],
        )?;
        Ok(())
    }

    /// Count an attempt that did not produce a category.
    pub fn count_classify_attempt(
        &self,
        account: &str,
        email_id: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_items SET classify_attempts = classify_attempts + 1
             WHERE account = ?1 AND email_id = ?2",
            params![account, email_id],
        )?;
        Ok(())
    }

    /// Store the model's category, unless the owner has set one meanwhile.
    pub fn set_mail_bucket(
        &self,
        account: &str,
        email_id: &str,
        bucket: Bucket,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_items SET bucket = ?3
             WHERE account = ?1 AND email_id = ?2 AND corrected = 0",
            params![account, email_id, bucket.as_str()],
        )?;
        Ok(())
    }

    /// The owner's category for one mail, remembered for its sender.
    pub fn correct_mail_bucket(
        &self,
        account: &str,
        email_id: &str,
        bucket: Bucket,
        at: DateTime<Utc>,
    ) -> Result<bool, rusqlite::Error> {
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE mail_items SET bucket = ?3, corrected = 1
             WHERE account = ?1 AND email_id = ?2",
            params![account, email_id, bucket.as_str()],
        )?;
        tx.execute(
            "INSERT INTO mail_corrections (sender_address, bucket, corrected_at)
             SELECT sender_address, ?3, ?4 FROM mail_items
             WHERE account = ?1 AND email_id = ?2 AND sender_address != ''
             ON CONFLICT(sender_address) DO UPDATE SET
                 bucket = excluded.bucket, corrected_at = excluded.corrected_at",
            params![account, email_id, bucket.as_str(), at.timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub fn sender_correction(&self, address: &str) -> Result<Option<Bucket>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let bucket: Option<String> = conn
            .query_row(
                "SELECT bucket FROM mail_corrections WHERE sender_address = ?1",
                params![address],
                |row| row.get(0),
            )
            .optional()?;
        Ok(bucket.as_deref().and_then(Bucket::parse))
    }

    /// Ask for a mail to be marked read at the next sync. A failed mark is queued again
    /// only by asking again. Returns the resulting state, `None` for an unknown mail.
    pub fn request_mail_read(
        &self,
        account: &str,
        email_id: &str,
    ) -> Result<Option<String>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_items SET read_state = 'pending'
             WHERE account = ?1 AND email_id = ?2 AND read_state != 'read'",
            params![account, email_id],
        )?;
        conn.query_row(
            "SELECT read_state FROM mail_items WHERE account = ?1 AND email_id = ?2",
            params![account, email_id],
            |row| row.get(0),
        )
        .optional()
    }

    pub fn pending_mail_reads(&self, account: &str) -> Result<Vec<String>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT email_id FROM mail_items WHERE account = ?1 AND read_state = 'pending'
             ORDER BY received_at",
        )?;
        let rows = stmt.query_map(params![account], |row| row.get(0))?;
        rows.collect()
    }

    pub fn finish_mail_read(
        &self,
        account: &str,
        email_id: &str,
        succeeded: bool,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_items SET read_state = ?3
             WHERE account = ?1 AND email_id = ?2 AND read_state = 'pending'",
            params![account, email_id, if succeeded { "read" } else { "failed" }],
        )?;
        Ok(())
    }

    /// Ask for a mail to be archived or deleted at the next sync. `false` for an
    /// unknown mail. One that is already done is left as it is.
    pub fn request_mail_action(
        &self,
        account: &str,
        email_id: &str,
        action: MailAction,
    ) -> Result<bool, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let known = conn
            .prepare("SELECT 1 FROM mail_items WHERE account = ?1 AND email_id = ?2")?
            .exists(params![account, email_id])?;
        if known {
            conn.execute(
                "INSERT INTO mail_actions (account, email_id, action, state)
                 VALUES (?1, ?2, ?3, 'pending')
                 ON CONFLICT(account, email_id) DO UPDATE SET
                     action = excluded.action, state = 'pending'
                 WHERE mail_actions.state != 'done'",
                params![account, email_id, action.as_str()],
            )?;
        }
        Ok(known)
    }

    pub fn pending_mail_actions(
        &self,
        account: &str,
        action: MailAction,
    ) -> Result<Vec<String>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT email_id FROM mail_actions
             WHERE account = ?1 AND action = ?2 AND state = 'pending'",
        )?;
        let rows = stmt.query_map(params![account, action.as_str()], |row| row.get(0))?;
        rows.collect()
    }

    pub fn finish_mail_action(
        &self,
        account: &str,
        email_id: &str,
        succeeded: bool,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "UPDATE mail_actions SET state = ?3
             WHERE account = ?1 AND email_id = ?2 AND state = 'pending'",
            params![account, email_id, if succeeded { "done" } else { "failed" }],
        )?;
        Ok(())
    }

    pub fn mail_last_opened(&self) -> Result<Option<DateTime<Utc>>, rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let millis: Option<i64> = conn
            .query_row(
                "SELECT last_opened_at FROM mail_screen WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(millis.map(time))
    }

    /// Record that the Mail screen was opened. Never moves backwards.
    pub fn set_mail_opened(&self, at: DateTime<Utc>) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        conn.execute(
            "INSERT INTO mail_screen (id, last_opened_at) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET
                 last_opened_at = MAX(mail_screen.last_opened_at, excluded.last_opened_at)",
            params![at.timestamp_millis()],
        )?;
        Ok(())
    }
}
