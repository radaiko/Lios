//! The news sync: once per interval every configured feed is read, then the model judges
//! what has no verdict yet. The two are locked apart, so a slow model never holds back
//! fetching.
//!
//! Titles, snippets and feed addresses are never logged.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use lios_connector_sdk::ErrorKind;
use lios_connectors::news::{self, FeedEntry, Fetched};
use tracing::{info, warn};

use crate::connectors::{NewsFeed, Registry};
use crate::news_rank::{prompt_version, RankInput, Ranker, BATCH};
use crate::news_store::FeedUpdate;
use crate::store::Store;

/// Most new articles taken from one feed at one fetch.
pub const PER_FEED_CAP: usize = 30;
/// Most items one ranking run asks about; the rest wait for the next.
const RANK_PER_RUN: u32 = 200;
const RANK_BUDGET: Duration = Duration::from_secs(600);
/// How long a settings change waits for the feeds before answering.
const RECHECK_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct NewsSettings {
    /// Empty when News is switched off.
    pub feeds: Vec<NewsFeed>,
    /// Empty means no prefilter.
    pub prompt: String,
    pub model: String,
    /// `None` without a model key or LiteLLM address.
    pub ranker: Option<Ranker>,
}

impl NewsSettings {
    pub fn urls(&self) -> Vec<String> {
        self.feeds.iter().map(|f| f.url.clone()).collect()
    }
}

/// An item passes when it has one of the include words, if there are any, and none of the
/// exclude words.
fn wanted(feed: &NewsFeed, entry: &FeedEntry) -> bool {
    let text = format!("{} {}", entry.title, entry.snippet).to_lowercase();
    let has = |word: &String| text.contains(&word.to_lowercase());
    (feed.include.is_empty() || feed.include.iter().any(has)) && !feed.exclude.iter().any(has)
}

pub struct NewsService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    http: reqwest::Client,
    rank_error: Mutex<Option<String>>,
    syncing: tokio::sync::Mutex<()>,
    ranking: tokio::sync::Mutex<()>,
}

impl NewsService {
    pub fn new(registry: Arc<Registry>, store: Arc<Store>, http: reqwest::Client) -> Self {
        Self {
            registry,
            store,
            http,
            rank_error: Mutex::new(None),
            syncing: Default::default(),
            ranking: Default::default(),
        }
    }

    /// Read on every use, so changes made in the app apply without a restart.
    pub fn settings(&self) -> NewsSettings {
        self.registry.news()
    }

    /// `(status, reason)` of the prefilter.
    pub fn ai_status(&self) -> (&'static str, Option<String>) {
        let settings = self.settings();
        if settings.prompt.is_empty() {
            return ("off", Some("no prompt is set".to_string()));
        }
        if settings.ranker.is_none() {
            return (
                "needs_key",
                Some("needs model key (and LITELLM_BASE_URL on the server)".to_string()),
            );
        }
        match self.rank_error.lock().expect("mutex poisoned").clone() {
            Some(error) => ("failing", Some(error)),
            None => ("ok", None),
        }
    }

    pub async fn run_loop(self: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.sync().await;
            self.rank_later();
        }
    }

    /// Fetch every feed, then judge what is new.
    pub async fn poll(&self) {
        self.sync().await;
        self.rank().await;
    }

    pub fn rank_later(self: &Arc<Self>) {
        let service = self.clone();
        tokio::spawn(async move { service.rank().await });
    }

    /// Fetch now, after a settings change. Ranking carries on in the background.
    pub async fn recheck(self: Arc<Self>) {
        let service = self.clone();
        let synced = tokio::spawn(async move {
            service.sync().await;
            service.rank_later();
        });
        let _ = tokio::time::timeout(RECHECK_WAIT, synced).await;
    }

    pub async fn sync(&self) {
        let _running = self.syncing.lock().await;
        let configured: Vec<String> = self
            .registry
            .news_feeds()
            .into_iter()
            .map(|f| f.url)
            .collect();
        if let Err(e) = self.store.prune_news_feeds(&configured) {
            warn!(error = %e, "failed to drop removed feeds");
        }
        for feed in self.settings().feeds {
            self.sync_feed(&feed).await;
        }
    }

    async fn sync_feed(&self, feed: &NewsFeed) {
        let stored = match self.store.news_feed(&feed.url) {
            Ok(state) => state,
            Err(e) => return warn!(error = %e, "failed to read a feed's state"),
        };
        let fetched = news::fetch(
            &self.http,
            &feed.url,
            stored.etag.as_deref(),
            stored.last_modified.as_deref(),
        )
        .await;
        let now = Utc::now();
        let stored = match fetched {
            Ok(Fetched::NotModified) => self.store.news_feed_unchanged(&feed.url, now),
            Ok(Fetched::Document(document))
                if document.entries.is_empty() && document.invalid > 0 =>
            {
                self.store
                    .news_feed_failed(&feed.url, now, "no entry has a title and a web link")
            }
            Ok(Fetched::Document(document)) => {
                let update = FeedUpdate {
                    url: &feed.url,
                    source: &feed.name,
                    document: &document,
                    cap: PER_FEED_CAP,
                };
                self.store
                    .apply_news_feed(&update, |entry| wanted(feed, entry), now)
                    .map(|new| {
                        info!(
                            feed = feed.name,
                            new,
                            invalid = document.invalid,
                            "feed read"
                        )
                    })
            }
            Err(e) => {
                warn!(feed = feed.name, "feed failed: {}", e.message);
                self.store.news_feed_failed(&feed.url, now, &e.to_string())
            }
        };
        if let Err(e) = stored {
            warn!(error = %e, "failed to store a feed");
        }
    }

    /// Ask the model about unjudged items, a batch at a time. A failed call leaves them
    /// for the next run.
    pub async fn rank(&self) {
        let _running = self.ranking.lock().await;
        let items = match self
            .store
            .news_to_rank(&self.settings().urls(), RANK_PER_RUN)
        {
            Ok(items) => items,
            Err(e) => return warn!(error = %e, "failed to read unjudged news"),
        };
        let started = Instant::now();
        let mut error = None;
        let mut asked = false;
        for batch in items.chunks(BATCH) {
            // A prompt or key changed meanwhile applies from the next batch on.
            let settings = self.settings();
            let Some(ranker) = settings.ranker.filter(|_| !settings.prompt.is_empty()) else {
                break;
            };
            if started.elapsed() > RANK_BUDGET {
                break;
            }
            let inputs: Vec<RankInput> = batch
                .iter()
                .map(|item| RankInput {
                    id: item.id,
                    title: &item.title,
                    source: &item.source,
                    snippet: &item.snippet,
                })
                .collect();
            asked = true;
            let version = prompt_version(&settings.prompt);
            let verdicts = match ranker.judge(&self.http, &settings.prompt, &inputs).await {
                Ok(verdicts) => verdicts,
                Err(e) => {
                    warn!("{e}");
                    error = Some(e.to_string());
                    // An unusable answer is about these items; anything else about the model.
                    if e.kind != ErrorKind::Parse {
                        break;
                    }
                    Vec::new()
                }
            };
            for item in batch {
                let stored = match verdicts.iter().find(|v| v.id == item.id) {
                    Some(verdict) => self
                        .store
                        .set_news_verdict(verdict, &version, ranker.model()),
                    None => self.store.count_news_attempt(item.id),
                };
                if let Err(e) = stored {
                    warn!(error = %e, "failed to store a news verdict");
                }
            }
        }
        if asked {
            *self.rank_error.lock().expect("mutex poisoned") = error;
        }
    }
}
