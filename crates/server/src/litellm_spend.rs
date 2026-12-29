//! Actual cost of LiteLLM aliases without rates (auto routers), from LiteLLM's spend log.
//!
//! `GET {LITELLM_BASE_URL}/user/daily/activity` reports per day, model group and API key
//! what was spent. `LIOS_LITELLM_SPEND_KEYS` says which keys belong to which machine.
//! Nothing here can fail an upload: without a figure a bucket stays unpriced.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use lios_connector_sdk::get_json;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::warn;

use crate::litellm_pricing::{CACHE_TTL, FAILURE_TTL};

const LABEL: &str = "LiteLLM GET /user/daily/activity";
/// For all pages together; the collectors give up on an upload after 30 seconds.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PAGES: u64 = 100;
const MIN_PREFIX_LEN: usize = 12;
const HASH_LEN: usize = 64;

/// Machine name to the hash prefixes of its LiteLLM API keys.
pub type SpendKeys = BTreeMap<String, Vec<String>>;

/// Spend per key hash; `None` when a figure of that key cannot be read.
type KeySpend = BTreeMap<String, Option<f64>>;
/// By day and model group.
type Activity = HashMap<(String, String), KeySpend>;

/// Parse `LIOS_LITELLM_SPEND_KEYS`. A key listed for two machines is refused, because
/// each of them would be charged all of its spend.
pub fn parse_spend_keys(raw: &str) -> Result<SpendKeys, String> {
    let object: BTreeMap<String, Vec<String>> = serde_json::from_str(raw)
        .map_err(|_| "must be a JSON object of machine name to a list of hash prefixes")?;
    let mut keys = SpendKeys::new();
    for (machine, prefixes) in object {
        let mut clean = Vec::with_capacity(prefixes.len());
        for prefix in prefixes {
            let prefix = prefix.trim().to_ascii_lowercase();
            if !(MIN_PREFIX_LEN..=HASH_LEN).contains(&prefix.len())
                || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
            {
                // The value is not repeated: it could be a key pasted by mistake.
                return Err(format!(
                    "an entry of {:?} is not a hash prefix of {MIN_PREFIX_LEN} to {HASH_LEN} hex characters",
                    machine.trim()
                ));
            }
            clean.push(prefix);
        }
        if keys.insert(machine.trim().to_string(), clean).is_some() {
            return Err("names a machine twice".to_string());
        }
    }
    let all: Vec<(&String, &String)> = keys
        .iter()
        .flat_map(|(machine, prefixes)| prefixes.iter().map(move |p| (machine, p)))
        .collect();
    for (i, (machine, prefix)) in all.iter().enumerate() {
        for (other, longer) in &all[i + 1..] {
            if machine != other && (prefix.starts_with(*longer) || longer.starts_with(*prefix)) {
                return Err(format!(
                    "{machine:?} and {other:?} list the same key, which would count its spend twice"
                ));
            }
        }
    }
    Ok(keys)
}

/// One bucket to price.
pub(crate) struct Usage<'a> {
    pub day: &'a str,
    pub alias: &'a str,
    pub tokens: u64,
}

type Cached = (Instant, Option<std::sync::Arc<Activity>>);

pub struct LiteLlmSpend {
    url: String,
    key: String,
    keys: SpendKeys,
    http: reqwest::Client,
    ttl: Duration,
    /// By first and last day; `None` means the lookup failed.
    cache: Mutex<HashMap<(String, String), Cached>>,
}

impl LiteLlmSpend {
    /// The key is only ever sent to this address; redirects are not followed.
    pub fn new(base_url: &str, key: String, keys: SpendKeys) -> Result<Self, reqwest::Error> {
        Ok(Self {
            url: format!(
                "{}/user/daily/activity",
                base_url.trim().trim_end_matches('/')
            ),
            key,
            keys,
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            ttl: CACHE_TTL,
            cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// The cost of each bucket of one machine, in order. The spend of a day and alias is
    /// split over its buckets by tokens, so that it is counted once. `reported` is what
    /// other buckets of that day and alias already carry, and is taken off first.
    pub(crate) async fn costs(
        &self,
        machine: &str,
        usage: &[Usage<'_>],
        reported: &HashMap<(&str, &str), f64>,
    ) -> Vec<Option<f64>> {
        let none = vec![None; usage.len()];
        let (Some(from), Some(to)) = (
            usage.iter().map(|u| u.day).min(),
            usage.iter().map(|u| u.day).max(),
        ) else {
            return none;
        };
        let Some(activity) = self.activity(from, to).await else {
            return none;
        };

        let mut tokens: BTreeMap<(&str, &str), f64> = BTreeMap::new();
        for u in usage {
            *tokens.entry((u.day, u.alias)).or_default() += u.tokens as f64;
        }
        let prefixes = self.keys.get(machine).map_or(&[][..], Vec::as_slice);
        let mut spent: HashMap<(&str, &str), f64> = HashMap::new();
        for &(day, alias) in tokens.keys() {
            let Some(group) = activity.get(&(day.to_string(), alias.to_string())) else {
                continue;
            };
            let mut own = group
                .iter()
                .filter(|(hash, _)| prefixes.iter().any(|p| hash.starts_with(p)))
                .map(|(_, spend)| *spend)
                .peekable();
            if own.peek().is_none() {
                warn!(
                    "LiteLLM spend: {alias} on {day} has no key of machine {machine:?} (keys there: {}); left unpriced",
                    short_hashes(group)
                );
                continue;
            }
            match own.sum::<Option<f64>>().filter(|s| s.is_finite()) {
                Some(total) => {
                    let taken = reported.get(&(day, alias)).copied().unwrap_or(0.0);
                    spent.insert((day, alias), (total - taken).max(0.0));
                }
                None => warn!("LiteLLM spend: {alias} on {day} has an unreadable figure"),
            }
        }

        usage
            .iter()
            .map(|u| {
                let key = (u.day, u.alias);
                let total = tokens[&key];
                let spend = spent.get(&key)?;
                (total > 0.0).then(|| spend * (u.tokens as f64 / total))
            })
            .collect()
    }

    async fn activity(&self, from: &str, to: &str) -> Option<std::sync::Arc<Activity>> {
        // The lock is not held while fetching: uploads that queued for a slow LiteLLM
        // one after another would outlast the collectors' timeout.
        let range = (from.to_string(), to.to_string());
        let mut cache = self.cache.lock().await;
        let ttl = self.ttl;
        cache.retain(|_, (at, activity)| {
            let ttl = match activity {
                Some(_) => ttl,
                None => ttl.min(FAILURE_TTL),
            };
            at.elapsed() < ttl
        });
        if let Some((_, activity)) = cache.get(&range) {
            return activity.clone();
        }
        drop(cache);
        let fetched = tokio::time::timeout(TIMEOUT, self.fetch(from, to))
            .await
            .unwrap_or_else(|_| Err(format!("{LABEL}: timed out")));
        let activity = match fetched {
            Ok(activity) => Some(std::sync::Arc::new(activity)),
            Err(message) => {
                warn!("LiteLLM usage stays unpriced: {message}");
                None
            }
        };
        self.cache
            .lock()
            .await
            .insert(range, (Instant::now(), activity.clone()));
        activity
    }

    /// All pages. LiteLLM pages over its spend rows, so a day can span several.
    async fn fetch(&self, from: &str, to: &str) -> Result<Activity, String> {
        let mut activity = Activity::new();
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}?start_date={from}&end_date={to}&page={page}&page_size=1000",
                self.url
            );
            let body = get_json(&self.http, &url, LABEL, Some(&self.key), &[])
                .await
                .map_err(|e| e.message)?;
            if !add_page(&mut activity, &body)? {
                return Ok(activity);
            }
        }
        Err(format!("{LABEL}: more than {MAX_PAGES} pages"))
    }
}

fn is_hash(value: &str) -> bool {
    value.len() == HASH_LEN && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The first 12 characters of the hashes, for the operator to fill the mapping with.
fn short_hashes(group: &KeySpend) -> String {
    let hashes: BTreeSet<&str> = group.keys().map(|h| &h[..MIN_PREFIX_LEN]).collect();
    if hashes.is_empty() {
        return "none".to_string();
    }
    hashes.into_iter().take(10).collect::<Vec<_>>().join(", ")
}

/// Add one page to `activity`; true when more pages follow.
fn add_page(activity: &mut Activity, body: &Value) -> Result<bool, String> {
    let results = body
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{LABEL}: no results list"))?;
    for result in results {
        let day = result
            .get("date")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{LABEL}: result without date"))?;
        let Some(groups) = result
            .pointer("/breakdown/model_groups")
            .and_then(Value::as_object)
        else {
            continue;
        };
        for (name, group) in groups {
            let keys = activity.entry((day.to_string(), name.clone())).or_default();
            let Some(breakdown) = group.get("api_key_breakdown").and_then(Value::as_object) else {
                continue;
            };
            // Only a full hash can be matched to a configured prefix.
            for (hash, entry) in breakdown.iter().filter(|(hash, _)| is_hash(hash)) {
                let spend = entry
                    .pointer("/metrics/spend")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite() && *s >= 0.0);
                let total = keys.entry(hash.to_ascii_lowercase()).or_insert(Some(0.0));
                *total = total.zip(spend).map(|(a, b)| a + b);
            }
        }
    }
    let meta = body.get("metadata");
    let number = |name: &str| meta.and_then(|m| m.get(name)).and_then(Value::as_u64);
    Ok(meta
        .and_then(|m| m.get("has_more"))
        .and_then(Value::as_bool)
        .unwrap_or_else(
            || matches!((number("page"), number("total_pages")), (Some(p), Some(t)) if p < t),
        ))
}
