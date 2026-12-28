//! The documents sync: once per interval the documents added since the last read are
//! listed, then the local model judges those without a verdict. The two are locked
//! apart, so a slow model never holds back fetching.
//!
//! The first read of a server is its baseline: what is there counts as known, not new.
//!
//! Titles, names and texts are never logged.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use lios_connector_sdk::{ConnectorError, ErrorKind};
use lios_connectors::paperless::{Document, PaperlessEndpoint, PaperlessSession};
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::connectors::Registry;
use crate::documents_judge::{DocumentText, Judge};
use crate::documents_store::DocumentItem;
use crate::news_rank::prompt_version;
use crate::store::Store;

/// Read this much before the cursor: a document can show up after a newer one. Known ids
/// are ignored.
const OVERLAP_HOURS: i64 = 24;
/// How much of a document's text the model sees. Not stored.
const EXCERPT_CHARS: usize = 4000;
const SNIPPET_CHARS: usize = 200;
const MAX_FIELD_CHARS: usize = 300;
const MAX_TAGS: usize = 20;
const JUDGE_PER_RUN: u32 = 50;
const JUDGE_BUDGET: Duration = Duration::from_secs(600);
/// Stop asking a model that keeps failing until the next run.
const MAX_MODEL_FAILURES: u32 = 3;
/// How long a settings change waits for the list before answering.
const RECHECK_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct DocumentSettings {
    pub enabled: bool,
    pub endpoint: Option<PaperlessEndpoint>,
    /// Empty means no classification.
    pub prompt: String,
    pub model: String,
    /// `None` without a model key or LiteLLM address.
    pub judge: Option<Judge>,
    /// The address of Paperless in a browser, for links.
    pub web_url: Option<String>,
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn clipped(mut d: Document) -> Document {
    // As precise as the stored cursor, or one just behind it would count as new later.
    d.added = DateTime::from_timestamp_millis(d.added.timestamp_millis()).unwrap_or(d.added);
    d.title = clip(&d.title, MAX_FIELD_CHARS);
    d.correspondent = d.correspondent.map(|c| clip(&c, MAX_FIELD_CHARS));
    d.document_type = d.document_type.map(|c| clip(&c, MAX_FIELD_CHARS));
    d.tags.truncate(MAX_TAGS);
    d.tags = d.tags.iter().map(|t| clip(t, MAX_FIELD_CHARS)).collect();
    d
}

fn source_of(endpoint: &PaperlessEndpoint) -> String {
    // Hashed: an address can hold a key.
    prompt_version(endpoint.url())
}

/// Page from the newest document down to the cursor, or without one down to the overlap
/// behind the newest, collecting by id. Returns the number of pages read.
async fn page_down(
    session: &mut PaperlessSession,
    cursor: Option<DateTime<Utc>>,
    found: &mut BTreeMap<i64, Document>,
) -> Result<u64, ConnectorError> {
    let mut visited = HashSet::new();
    let mut newest = cursor;
    for page in 1.. {
        let loaded = session.documents(page).await?;
        let documents: Vec<Document> = loaded.documents.into_iter().map(clipped).collect();
        // Without this order the paging would stop too early. Only within a page: a
        // document added meanwhile moves others onto the next one.
        if documents
            .windows(2)
            .any(|pair| pair[1].added > pair[0].added)
        {
            return Err(ConnectorError::parse(
                "list_documents: not ordered by the time added",
            ));
        }
        let last = documents.last().map(|d| d.added);
        let mut progressed = false;
        for document in documents {
            newest = newest.max(Some(document.added));
            progressed |= visited.insert(document.id);
            found.insert(document.id, document);
        }
        let floor = cursor
            .or(newest)
            .map(|at| at - chrono::Duration::hours(OVERLAP_HOURS));
        let reached = matches!((last, floor), (Some(last), Some(floor)) if last < floor);
        if reached || !loaded.has_next {
            return Ok(page);
        }
        // Or a server repeating itself would be read forever.
        if !progressed {
            return Err(ConnectorError::parse(
                "list_documents: a page brought nothing new",
            ));
        }
    }
    unreachable!("the pages do not run out")
}

pub struct DocumentService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    http: reqwest::Client,
    tz: Tz,
    judge_error: Mutex<Option<String>>,
    syncing: tokio::sync::Mutex<()>,
    judging: tokio::sync::Mutex<()>,
}

impl DocumentService {
    pub fn new(registry: Arc<Registry>, store: Arc<Store>, http: reqwest::Client, tz: Tz) -> Self {
        Self {
            registry,
            store,
            http,
            tz,
            judge_error: Mutex::new(None),
            syncing: Default::default(),
            judging: Default::default(),
        }
    }

    /// Read on every use, so changes made in the app apply without a restart.
    pub fn settings(&self) -> DocumentSettings {
        self.registry.documents()
    }

    fn day(&self, at: DateTime<Utc>) -> NaiveDate {
        at.with_timezone(&self.tz).date_naive()
    }

    /// `(status, reason)` of the classification.
    pub fn ai_status(&self) -> (&'static str, Option<String>) {
        let settings = self.settings();
        if settings.prompt.is_empty() {
            return ("off", Some("no prompt is set".to_string()));
        }
        if settings.judge.is_none() {
            return (
                "needs_key",
                Some("needs model key (and LITELLM_BASE_URL on the server)".to_string()),
            );
        }
        match self.judge_error.lock().expect("mutex poisoned").clone() {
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

    /// Read what is new, then judge it.
    pub async fn poll(&self) {
        self.sync().await;
        self.judge().await;
    }

    /// Read now, after a settings change. Classification carries on in the background.
    pub async fn recheck(self: Arc<Self>) {
        let (synced, wait) = oneshot::channel();
        tokio::spawn(async move {
            self.sync().await;
            let _ = synced.send(());
            self.judge().await;
        });
        let _ = tokio::time::timeout(RECHECK_WAIT, wait).await;
    }

    pub async fn sync(&self) {
        let _running = self.syncing.lock().await;
        let settings = self.settings();
        let Some(endpoint) = settings.endpoint.filter(|_| settings.enabled) else {
            return;
        };
        if let Err(e) = self.store.use_document_source(&source_of(&endpoint)) {
            return warn!(error = %e, "failed to prepare the document store");
        }
        match self.read(&endpoint).await {
            Ok(new) => info!(new, "documents read"),
            Err(e) => {
                warn!("documents: {e}");
                let kind = match e.kind {
                    // A rejected token means there is no connection, not old data.
                    ErrorKind::Unauthorized | ErrorKind::Forbidden => "not_connected",
                    ref kind => kind.as_str(),
                };
                if let Err(e) = self
                    .store
                    .documents_failed(Utc::now(), kind, &e.to_string())
                {
                    warn!(error = %e, "failed to store the document status");
                }
            }
        }
    }

    async fn read(&self, endpoint: &PaperlessEndpoint) -> Result<u64, ConnectorError> {
        let mut session = PaperlessSession::open(&self.http, endpoint).await?;
        let result = self.read_with(&mut session).await;
        session.close().await;
        result
    }

    /// Read the documents since the cursor, or for a baseline the overlap behind the
    /// newest, and store them all or nothing.
    async fn read_with(&self, session: &mut PaperlessSession) -> Result<u64, ConnectorError> {
        let store_error = |_| ConnectorError::new(ErrorKind::Io, None, "database error");
        let cursor = self.store.document_sync().map_err(store_error)?.cursor;
        let overlap = chrono::Duration::hours(OVERLAP_HOURS);
        let mut found = BTreeMap::new();
        // A document deleted while paging moves a later one onto a page already read, so
        // more than one page is read twice.
        if page_down(session, cursor, &mut found).await? > 1 {
            page_down(session, cursor, &mut found).await?;
        }
        let newest = found.values().map(|d: &Document| d.added).max().max(cursor);
        let floor = cursor.or(newest).map(|at| at - overlap);
        // Older ones were there before.
        let mut documents: Vec<Document> = found
            .into_values()
            .filter(|d| floor.is_none_or(|floor| d.added >= floor))
            .collect();
        documents.sort_by_key(|d| (d.added, d.id));
        let now = Utc::now();
        let next = newest.unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        self.store
            .apply_documents(&documents, cursor.is_none(), next, now, self.day(now))
            .map_err(store_error)
    }

    /// Ask the model about documents without a verdict. A failed call leaves them for
    /// the next run.
    pub async fn judge(&self) {
        let _running = self.judging.lock().await;
        let items = match self.store.documents_to_judge(JUDGE_PER_RUN) {
            Ok(items) => items,
            Err(e) => return warn!(error = %e, "failed to read unclassified documents"),
        };
        if items.is_empty() {
            *self.judge_error.lock().expect("mutex poisoned") = None;
            return;
        }
        let settings = self.settings();
        if settings.judge.is_none() || settings.prompt.is_empty() {
            return;
        }
        let Some(endpoint) = settings.endpoint.filter(|_| settings.enabled) else {
            return;
        };
        let mut session = match PaperlessSession::open(&self.http, &endpoint).await {
            Ok(session) => session,
            // The source status says why.
            Err(e) => return warn!("documents: {e}"),
        };
        let started = Instant::now();
        let mut failures = 0;
        let mut error = None;
        let mut asked = false;
        for item in &items {
            // A prompt or key changed meanwhile applies from the next document on.
            let settings = self.settings();
            let Some(judge) = settings.judge.filter(|_| !settings.prompt.is_empty()) else {
                break;
            };
            // Another server's ids mean other documents.
            let same_source = settings
                .endpoint
                .is_some_and(|e| settings.enabled && e.url() == endpoint.url());
            if !same_source || failures >= MAX_MODEL_FAILURES || started.elapsed() > JUDGE_BUDGET {
                break;
            }
            let content = match session.content(item.id).await {
                Ok(content) => content,
                Err(e) => {
                    warn!("documents: {e}");
                    // Without its text a document cannot be judged: say so.
                    failures += 1;
                    asked = true;
                    error = Some(e.to_string());
                    self.count_attempt(item);
                    continue;
                }
            };
            asked = true;
            match self
                .judge_one(&judge, &settings.prompt, item, &content)
                .await
            {
                Ok(()) => failures = 0,
                Err(e) => {
                    warn!("{e}");
                    // An unusable answer is about this document; anything else about
                    // the model.
                    if e.kind != ErrorKind::Parse {
                        failures += 1;
                    }
                    error = Some(e.to_string());
                    self.count_attempt(item);
                }
            }
        }
        session.close().await;
        if asked {
            *self.judge_error.lock().expect("mutex poisoned") = error;
        }
    }

    async fn judge_one(
        &self,
        judge: &Judge,
        prompt: &str,
        item: &DocumentItem,
        content: &str,
    ) -> Result<(), ConnectorError> {
        let text: Vec<&str> = content.split_whitespace().collect();
        let excerpt = clip(&text.join(" "), EXCERPT_CHARS);
        if let Err(e) = self
            .store
            .set_document_snippet(item.id, &clip(&excerpt, SNIPPET_CHARS))
        {
            warn!(error = %e, "failed to store a document snippet");
        }
        let verdict = judge
            .judge(
                &self.http,
                prompt,
                DocumentText {
                    title: &item.title,
                    correspondent: item.correspondent.as_deref(),
                    document_type: item.document_type.as_deref(),
                    tags: &item.tags,
                    created: item.created.as_deref(),
                    excerpt: &excerpt,
                },
            )
            .await?;
        if let Err(e) = self.store.set_document_verdict(
            item.id,
            &verdict,
            &prompt_version(prompt),
            judge.model(),
            |at| self.day(at),
        ) {
            warn!(error = %e, "failed to store a document verdict");
        }
        Ok(())
    }

    fn count_attempt(&self, item: &DocumentItem) {
        if let Err(e) = self.store.count_document_attempt(item.id) {
            warn!(error = %e, "failed to count a classification attempt");
        }
    }
}
