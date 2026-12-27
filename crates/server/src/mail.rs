//! The mail sync: once per interval, per configured account, send the queued mark-read
//! requests, store new INBOX mail, then classify what is still unclassified.
//!
//! Subjects, senders and bodies are never logged.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use lios_connector_sdk::{ConnectorError, ErrorKind};
use lios_connectors::mail::{MailAccount, MARK_BATCH, PAGE_SIZE};
use lios_connectors::{MailEndpoint, MailHeader, MailSession, MarkResult};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::connectors::Registry;
use crate::mail_classify::{Classifier, MailText};
use crate::mail_store::{MailAction, MailItem, NewMail};
use crate::store::Store;

/// How far a first sync looks back.
const FIRST_SYNC_DAYS: i64 = 7;
/// Re-read this much before the cursor: covers clock differences and mail that shows up
/// late. Known ids are ignored.
const OVERLAP_HOURS: i64 = 24;
/// A time window with more mails than this is halved before it is read.
const MAX_WINDOW_MAILS: u64 = 1000;
const MAX_WINDOWS: usize = 40;
const BODY_CHARS: usize = 2000;
const SNIPPET_CHARS: usize = 200;
const BODY_BATCH: usize = 10;
const CLASSIFY_PER_ACCOUNT: u32 = 100;
const CLASSIFY_BUDGET: Duration = Duration::from_secs(600);
/// Stop asking a model that keeps failing until the next sync.
const MAX_MODEL_FAILURES: u32 = 3;
const MAX_FIELD_CHARS: usize = 500;
/// How long a settings change waits for the connection check before answering.
const RECHECK_WAIT: Duration = Duration::from_secs(20);

pub fn provider(account: &str) -> String {
    format!("mail:{account}")
}

#[derive(Clone)]
pub struct MailSettings {
    /// The accounts that are switched on, in order.
    pub accounts: Vec<String>,
    pub endpoint: Option<MailEndpoint>,
    pub classifier: Option<Classifier>,
}

pub struct MailService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    http: reqwest::Client,
    classifier_error: Mutex<Option<String>>,
    /// Fetching and classifying are locked apart, so a connection check after a
    /// settings change does not wait for the model.
    syncing: tokio::sync::Mutex<()>,
    classifying: tokio::sync::Mutex<()>,
}

impl MailService {
    pub fn new(registry: Arc<Registry>, store: Arc<Store>, http: reqwest::Client) -> Self {
        Self {
            registry,
            store,
            http,
            classifier_error: Mutex::new(None),
            syncing: Default::default(),
            classifying: Default::default(),
        }
    }

    /// Read on every use, so changes made in the app apply without a restart.
    pub fn settings(&self) -> MailSettings {
        self.registry.mail()
    }

    /// `(status, reason)` of the classifier.
    pub fn classifier_status(&self) -> (&'static str, Option<String>) {
        if self.settings().classifier.is_none() {
            return (
                "not_configured",
                Some("LITELLM_BASE_URL or the model key is not set".to_string()),
            );
        }
        match self
            .classifier_error
            .lock()
            .expect("mutex poisoned")
            .clone()
        {
            Some(error) => ("failing", Some(error)),
            None => ("ok", None),
        }
    }

    pub async fn run_loop(self: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.poll().await;
        }
    }

    /// One sync of every account that is switched on, then classification.
    pub async fn poll(&self) {
        let reachable = self.sync().await;
        self.classify(&reachable).await;
    }

    /// Sync now, after a settings change. Returns once the accounts have a fresh status
    /// (or after a while on a slow server); classification carries on in the background.
    pub async fn recheck(self: Arc<Self>) {
        let (synced, wait) = oneshot::channel();
        tokio::spawn(async move {
            let reachable = self.sync().await;
            let _ = synced.send(());
            self.classify(&reachable).await;
        });
        let _ = tokio::time::timeout(RECHECK_WAIT, wait).await;
    }

    /// Send queued marks and store new mail. Returns the accounts that could be read.
    async fn sync(&self) -> Vec<String> {
        let _running = self.syncing.lock().await;
        let settings = self.settings();
        let accounts = &settings.accounts;
        let mut reachable = Vec::new();
        if accounts.is_empty() {
            return reachable;
        }
        let Some(endpoint) = &settings.endpoint else {
            for account in accounts {
                self.attempt_failed(
                    account,
                    "not_connected",
                    "the mail server URL or token is not set",
                );
            }
            return reachable;
        };
        // Queued mark-read requests stay queued while the server cannot be reached:
        // nothing has been sent yet.
        let mut session = match MailSession::open(&self.http, endpoint).await {
            Ok(session) => session,
            Err(e) => {
                self.all_failed(accounts, &e);
                return reachable;
            }
        };
        let offered = match session.accounts().await {
            Ok(offered) => offered,
            Err(e) => {
                self.all_failed(accounts, &e);
                session.close().await;
                return reachable;
            }
        };

        for account in accounts {
            if let Some(reason) = unavailable_reason(account, &offered) {
                self.attempt_failed(account, "not_connected", reason);
                continue;
            }
            self.send_reads(&mut session, account).await;
            // After the marks: a moved mail can no longer be marked.
            self.send_actions(&mut session, account).await;
            match self.sync_account(&mut session, account).await {
                Ok(new) => {
                    self.record(account, None);
                    info!(provider = provider(account), new, "mail synced");
                    reachable.push(account.clone());
                }
                Err(e) => self.attempt_failed(account, error_kind(&e), &e.to_string()),
            }
        }
        session.close().await;
        reachable
    }

    fn record(&self, account: &str, error: Option<(&str, &str)>) {
        if let Err(e) = self.store.record_mail_attempt(account, Utc::now(), error) {
            warn!(provider = provider(account), error = %e, "failed to store mail status");
        }
    }

    fn attempt_failed(&self, account: &str, kind: &str, reason: &str) {
        warn!(
            provider = provider(account),
            "mail sync unavailable: {reason}"
        );
        self.record(account, Some((kind, reason)));
    }

    fn all_failed(&self, accounts: &[String], error: &ConnectorError) {
        for account in accounts {
            self.attempt_failed(account, error_kind(error), &error.to_string());
        }
    }

    async fn send_reads(&self, session: &mut MailSession, account: &str) {
        let pending = match self.store.pending_mail_reads(account) {
            Ok(pending) => pending,
            Err(e) => return warn!(error = %e, "failed to read queued mail marks"),
        };
        for batch in pending.chunks(MARK_BATCH) {
            // A call that failed may or may not have taken effect: report it as failed
            // rather than sending it again by itself.
            let results = session.mark_read(account, batch).await.unwrap_or_else(|e| {
                warn!(provider = provider(account), "mark read failed: {e}");
                batch
                    .iter()
                    .map(|id| (id.clone(), MarkResult::Unknown))
                    .collect()
            });
            for (id, result) in results {
                let ok = result == MarkResult::Succeeded;
                if let Err(e) = self.store.finish_mail_read(account, &id, ok) {
                    warn!(error = %e, "failed to store a mail mark result");
                }
            }
        }
    }

    /// Carry out queued archive and delete requests. Like marks, they are not repeated
    /// by themselves.
    async fn send_actions(&self, session: &mut MailSession, account: &str) {
        for action in [MailAction::Archive, MailAction::Delete] {
            let pending = match self.store.pending_mail_actions(account, action) {
                Ok(pending) => pending,
                Err(e) => return warn!(error = %e, "failed to read queued mail actions"),
            };
            for batch in pending.chunks(MARK_BATCH) {
                let sent = match action {
                    MailAction::Archive => session.archive(account, batch).await,
                    MailAction::Delete => session.trash(account, batch).await,
                };
                let results = sent.unwrap_or_else(|e| {
                    warn!(
                        provider = provider(account),
                        "mail {} failed: {e}",
                        action.as_str()
                    );
                    batch
                        .iter()
                        .map(|id| (id.clone(), MarkResult::Unknown))
                        .collect()
                });
                for (id, result) in results {
                    let ok = result == MarkResult::Succeeded;
                    if let Err(e) = self.store.finish_mail_action(account, &id, ok) {
                        warn!(error = %e, "failed to store a mail action result");
                    }
                }
            }
        }
    }

    /// Store everything since the cursor. The range is read in time windows small enough
    /// to page through, and the cursor advances after each fully stored window.
    async fn sync_account(
        &self,
        session: &mut MailSession,
        account: &str,
    ) -> Result<usize, ConnectorError> {
        let store_error = |_| ConnectorError::new(ErrorKind::Io, None, "database error");
        let now = Utc::now();
        let cursor = self.store.mail_sync(account).map_err(store_error)?.cursor;
        let mut from = match cursor {
            Some(cursor) => cursor - chrono::Duration::hours(OVERLAP_HOURS),
            None => now - chrono::Duration::days(FIRST_SYNC_DAYS),
        };
        let mut new = 0;
        for _ in 0..MAX_WINDOWS {
            let mut to = now;
            let mut page = session.list(account, from, to, 1).await?;
            while page.total > MAX_WINDOW_MAILS && to - from > chrono::Duration::seconds(1) {
                to = from + (to - from) / 2;
                page = session.list(account, from, to, 1).await?;
            }
            let total = page.total;
            let pages = total.min(MAX_WINDOW_MAILS).div_ceil(PAGE_SIZE).max(1);
            if total > MAX_WINDOW_MAILS {
                warn!(
                    provider = provider(account),
                    total, "too many mails in one second; the rest is skipped"
                );
            }
            for number in 1..=pages {
                if number > 1 {
                    page = session.list(account, from, to, number).await?;
                }
                // Mail removed while paging shifts later mails to earlier pages.
                if page.total < total {
                    return Err(ConnectorError::new(
                        ErrorKind::Io,
                        None,
                        "mailbox changed while reading; retried at the next sync",
                    ));
                }
                let mails: Vec<NewMail> = page.emails.iter().map(|h| new_mail(h, now)).collect();
                new += self
                    .store
                    .insert_mails(account, &mails, Utc::now())
                    .map_err(store_error)?;
            }
            self.store
                .advance_mail_cursor(account, to)
                .map_err(store_error)?;
            if to >= now {
                return Ok(new);
            }
            from = to;
        }
        Err(ConnectorError::new(
            ErrorKind::Io,
            None,
            "still catching up on older mail",
        ))
    }

    /// Fetch text for mails lacking a snippet or category and ask the model about the
    /// latter. Failures leave the mail unclassified for the next sync.
    async fn classify(&self, accounts: &[String]) {
        let _running = self.classifying.lock().await;
        let Some(endpoint) = self.settings().endpoint else {
            return;
        };
        // No session when there is nothing to fetch.
        let need_bucket = self.settings().classifier.is_some();
        let waiting = accounts.iter().any(|account| {
            self.store
                .mails_to_classify(account, need_bucket, 1)
                .is_ok_and(|items| !items.is_empty())
        });
        if !waiting {
            return;
        }
        let mut session = match MailSession::open(&self.http, &endpoint).await {
            Ok(session) => session,
            Err(e) => return warn!("mail content unavailable: {e}"),
        };
        let started = Instant::now();
        let mut model_failures = 0;
        let mut model_error = None;
        let mut asked = false;
        for account in accounts {
            let items = match self.store.mails_to_classify(
                account,
                self.settings().classifier.is_some(),
                CLASSIFY_PER_ACCOUNT,
            ) {
                Ok(items) => items,
                Err(e) => {
                    warn!(error = %e, "failed to read unclassified mail");
                    continue;
                }
            };
            for batch in items.chunks(BODY_BATCH) {
                // An account or key removed meanwhile is no longer used.
                let settings = self.settings();
                if started.elapsed() > CLASSIFY_BUDGET || !settings.accounts.contains(account) {
                    break;
                }
                let classifier = settings.classifier.as_ref();
                let ids: Vec<String> = batch.iter().map(|m| m.email_id.clone()).collect();
                let bodies = match session.bodies(account, &ids, BODY_CHARS).await {
                    Ok(bodies) => bodies,
                    Err(e) => {
                        warn!(
                            provider = provider(account),
                            "mail content unavailable: {e}"
                        );
                        Default::default()
                    }
                };
                for item in batch {
                    let Some(body) = bodies.get(&item.email_id) else {
                        self.count_attempt(item);
                        continue;
                    };
                    if let Err(e) =
                        self.store
                            .set_mail_snippet(&item.account, &item.email_id, &snippet(body))
                    {
                        warn!(error = %e, "failed to store a mail snippet");
                    }
                    let Some(classifier) = classifier else {
                        continue;
                    };
                    if item.bucket.is_some() || model_failures >= MAX_MODEL_FAILURES {
                        continue;
                    }
                    asked = true;
                    let correction = self
                        .store
                        .sender_correction(&item.sender_address)
                        .unwrap_or_default();
                    let mail = MailText {
                        subject: &item.subject,
                        sender: &format!("{} <{}>", item.sender_name, item.sender_address),
                        body,
                        correction,
                    };
                    match classifier.classify(&self.http, mail).await {
                        Ok(bucket) => {
                            model_failures = 0;
                            if let Err(e) =
                                self.store
                                    .set_mail_bucket(&item.account, &item.email_id, bucket)
                            {
                                warn!(error = %e, "failed to store a mail category");
                            }
                        }
                        Err(e) => {
                            // An unusable answer is about this mail, not the model.
                            if e.kind != ErrorKind::Parse {
                                model_failures += 1;
                            }
                            warn!(provider = provider(account), "{e}");
                            model_error = Some(e.to_string());
                            self.count_attempt(item);
                        }
                    }
                }
            }
        }
        if asked {
            *self.classifier_error.lock().expect("mutex poisoned") = model_error;
        }
        session.close().await;
    }

    fn count_attempt(&self, item: &MailItem) {
        if let Err(e) = self
            .store
            .count_classify_attempt(&item.account, &item.email_id)
        {
            warn!(error = %e, "failed to count a classification attempt");
        }
    }
}

fn unavailable_reason(account: &str, offered: &[MailAccount]) -> Option<&'static str> {
    match offered.iter().find(|a| a.account_name == account) {
        None => Some("the mail server does not offer this account"),
        Some(a) if !a.can_receive => Some("the mail server cannot receive for this account"),
        Some(_) => None,
    }
}

fn error_kind(error: &ConnectorError) -> &'static str {
    match error.kind {
        // A rejected token means there is no connection, not that data is merely old.
        ErrorKind::Unauthorized | ErrorKind::Forbidden => "not_connected",
        ref kind => kind.as_str(),
    }
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// `Name <address>` or a bare address. Without a name the address is shown.
fn split_sender(sender: &str) -> (String, String) {
    let sender = sender.trim();
    let (name, address) = match sender.rsplit_once('<') {
        Some((name, rest)) => (name, rest.trim_end_matches('>')),
        None => ("", sender),
    };
    let name = name.trim().trim_matches('"').trim();
    let address = address.trim().to_lowercase();
    let name = if name.is_empty() { &address } else { name };
    (clip(name, MAX_FIELD_CHARS), clip(&address, MAX_FIELD_CHARS))
}

fn new_mail(header: &MailHeader, now: DateTime<Utc>) -> NewMail {
    let (sender_name, sender_address) = split_sender(&header.sender);
    NewMail {
        email_id: header.email_id.clone(),
        subject: clip(&header.subject, MAX_FIELD_CHARS),
        sender_name,
        sender_address,
        // The date is the sender's claim; it may not put a mail in the future.
        received_at: header.date.map_or(now, |d| d.min(now)),
    }
}

fn snippet(body: &str) -> String {
    let words: Vec<&str> = body.split_whitespace().take(SNIPPET_CHARS).collect();
    clip(&words.join(" "), SNIPPET_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_sender_and_shortens_snippet() {
        assert_eq!(
            split_sender("\"Ada Example\" <Ada@Example.test>"),
            ("Ada Example".into(), "ada@example.test".into())
        );
        assert_eq!(
            split_sender("bob@example.test"),
            ("bob@example.test".into(), "bob@example.test".into())
        );
        assert_eq!(snippet("a \r\n\n  b"), "a b");
        assert_eq!(snippet(&"ä".repeat(500)).chars().count(), SNIPPET_CHARS);
    }
}
