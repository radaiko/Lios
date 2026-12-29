//! Estimated cost for usage of LiteLLM aliases, which T3 and Hermes cannot price.
//!
//! The rates come from `GET {LITELLM_BASE_URL}/model/info` and are cached for a short
//! time, because an alias's upstream model and rates can change from one day to the next.
//! Nothing here can fail an upload: without rates a bucket stays unpriced.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lios_connector_sdk::get_json;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::warn;

use crate::hermes_usage::HermesBucket;
use crate::t3_usage::T3Bucket;

pub const ALIAS_PREFIX: &str = "litellm/";
pub const CACHE_TTL: Duration = Duration::from_secs(3600);
/// Uploads that arrive together do not each wait for a LiteLLM that just failed.
const FAILURE_TTL: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_secs(5);

/// USD per token.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_creation: Option<f64>,
}

impl Rates {
    /// Reasoning tokens are part of the output tokens, so they are not priced again.
    fn cost(&self, input: u64, cache_read: u64, cache_creation: u64, output: u64) -> f64 {
        input as f64 * self.input
            + cache_read as f64 * self.cache_read.unwrap_or(self.input)
            + cache_creation as f64 * self.cache_creation.unwrap_or(self.input)
            + output as f64 * self.output
    }
}

type RateTable = Arc<HashMap<String, Rates>>;

pub struct LiteLlmPricing {
    url: String,
    key: String,
    http: reqwest::Client,
    ttl: Duration,
    /// The last lookup; `None` rates mean it failed.
    cache: Mutex<Option<(Instant, Option<RateTable>)>>,
}

impl LiteLlmPricing {
    /// The key is only ever sent to this address; redirects are not followed.
    pub fn new(base_url: &str, key: String) -> Result<Self, reqwest::Error> {
        Ok(Self {
            url: format!("{}/model/info", base_url.trim().trim_end_matches('/')),
            key,
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            ttl: CACHE_TTL,
            cache: Mutex::new(None),
        })
    }

    pub fn with_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Set the estimate on every bucket of a LiteLLM alias that T3 left unpriced. A
    /// bucket T3 priced in part is left alone, so that no token is counted twice.
    pub async fn estimate(&self, buckets: &mut [T3Bucket]) {
        let wanted = |b: &T3Bucket| {
            b.model.starts_with(ALIAS_PREFIX) && b.unpriced_tokens > 0 && b.cost_usd == 0.0
        };
        if !buckets.iter().any(wanted) {
            return;
        }
        let Some(rates) = self.rates().await else {
            return;
        };
        let mut unknown = BTreeSet::new();
        for bucket in buckets.iter_mut().filter(|b| wanted(b)) {
            let alias = &bucket.model[ALIAS_PREFIX.len()..];
            match rates.get(alias) {
                Some(rates) => {
                    let cost = rates.cost(
                        bucket.uncached_input_tokens,
                        bucket.cached_input_tokens,
                        bucket.cache_creation_tokens,
                        bucket.output_tokens,
                    );
                    bucket.estimated_cost_usd = cost.is_finite().then_some(cost);
                }
                None => {
                    unknown.insert(alias.to_string());
                }
            }
        }
        warn_unknown(unknown);
    }

    /// Set the estimate on every Hermes bucket without a cost Hermes can be trusted on.
    /// Hermes names a model by its alias, with or without the `litellm/` prefix.
    pub async fn estimate_hermes(&self, buckets: &mut [HermesBucket]) {
        let wanted = |b: &HermesBucket| !b.has_trusted_cost() && b.tokens() > 0;
        if !buckets.iter().any(wanted) {
            return;
        }
        let Some(rates) = self.rates().await else {
            return;
        };
        let mut unknown = BTreeSet::new();
        for bucket in buckets.iter_mut().filter(|b| wanted(b)) {
            let found = rates.get(&bucket.model).or_else(|| {
                let alias = bucket.model.strip_prefix(ALIAS_PREFIX)?;
                rates.get(alias)
            });
            match found {
                Some(rates) => {
                    let cost = rates.cost(
                        bucket.input_tokens,
                        bucket.cache_read_tokens,
                        bucket.cache_write_tokens,
                        bucket.output_tokens,
                    );
                    bucket.litellm_cost_usd = cost.is_finite().then_some(cost);
                }
                None => {
                    unknown.insert(bucket.model.clone());
                }
            }
        }
        warn_unknown(unknown);
    }

    async fn rates(&self) -> Option<RateTable> {
        let mut cache = self.cache.lock().await;
        if let Some((at, rates)) = cache.as_ref() {
            let ttl = match rates {
                Some(_) => self.ttl,
                None => self.ttl.min(FAILURE_TTL),
            };
            if at.elapsed() < ttl {
                return rates.clone();
            }
        }
        let fetched = get_json(
            &self.http,
            &self.url,
            "LiteLLM GET /model/info",
            Some(&self.key),
            &[],
        )
        .await
        .map_err(|e| e.message)
        .and_then(|body| parse_model_info(&body));
        match fetched {
            Ok(rates) => {
                let rates = Arc::new(rates);
                *cache = Some((Instant::now(), Some(rates.clone())));
                Some(rates)
            }
            Err(message) => {
                // Old rates are not used: they may no longer be the alias's rates.
                *cache = Some((Instant::now(), None));
                warn!("LiteLLM usage stays unpriced: {message}");
                None
            }
        }
    }
}

fn warn_unknown(unknown: BTreeSet<String>) {
    if !unknown.is_empty() {
        let names: Vec<String> = unknown.into_iter().take(10).collect();
        warn!("LiteLLM has no rates for: {}", names.join(", "));
    }
}

/// Aliases with at least an input and an output rate. An alias with several deployments
/// takes the first that has both.
fn parse_model_info(body: &Value) -> Result<HashMap<String, Rates>, String> {
    let data = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "LiteLLM GET /model/info: no data list".to_string())?;
    let mut table = HashMap::new();
    for entry in data {
        let Some(name) = entry.get("model_name").and_then(Value::as_str) else {
            continue;
        };
        let rate = |field: &str| {
            entry
                .get("model_info")
                .and_then(|info| info.get(field))
                .and_then(Value::as_f64)
                .filter(|r| r.is_finite() && *r >= 0.0)
        };
        let (Some(input), Some(output)) =
            (rate("input_cost_per_token"), rate("output_cost_per_token"))
        else {
            continue;
        };
        table.entry(name.to_string()).or_insert(Rates {
            input,
            output,
            cache_read: rate("cache_read_input_token_cost"),
            cache_creation: rate("cache_creation_input_token_cost"),
        });
    }
    Ok(table)
}
