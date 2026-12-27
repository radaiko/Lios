use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use lios_connector_sdk::{Connector, ErrorKind, ProviderValues};
use tracing::{info, warn};

use crate::connectors::Registry;
use crate::store::Store;

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

async fn fetch_supplementary(
    connector: &dyn Connector,
    http: &reqwest::Client,
    now: DateTime<Utc>,
) -> Option<ProviderValues> {
    let provider = connector.provider();
    match tokio::time::timeout(FETCH_TIMEOUT, connector.fetch_supplementary(http, now)).await {
        Ok(values) => values,
        Err(_) => {
            warn!(
                provider,
                "supplementary fetch timed out after {}s",
                FETCH_TIMEOUT.as_secs()
            );
            None
        }
    }
}

fn record_attempt(
    store: &Store,
    provider: &str,
    now: DateTime<Utc>,
    outcome: &str,
    error: Option<&str>,
    values: Option<&ProviderValues>,
) -> Option<i64> {
    let id = match store.record(provider, now, outcome, error, values) {
        Ok(id) => id,
        Err(e) => {
            warn!(provider, error = %e, "failed to store snapshot");
            return None;
        }
    };
    if let Some(values) = values {
        if !values.daily.is_empty() {
            if let Err(e) = store.upsert_daily(provider, &values.daily) {
                warn!(provider, error = %e, "failed to store daily usage");
            }
        }
        if let Some(window) = &values.daily_window {
            if let Err(e) = store.upsert_daily_coverage(provider, &window.from, &window.to) {
                warn!(provider, error = %e, "failed to store daily coverage");
            }
        }
    }
    Some(id)
}

/// Run one connector and append the outcome to the history.
///
/// When the main values are unavailable (not connected, error or timeout), a connector may
/// still supply supplementary history values (for example LiteLLM traffic counts).
pub async fn run_connector(
    store: &Store,
    connector: &dyn Connector,
    http: &reqwest::Client,
    now: DateTime<Utc>,
) {
    let provider = connector.provider();
    let status = connector.connection();
    if !status.is_ready() {
        let detail = status.detail.unwrap_or_else(|| "not connected".to_string());
        let supplementary = fetch_supplementary(connector, http, now).await;
        if let Some(id) = record_attempt(
            store,
            provider,
            now,
            "not_connected",
            Some(&detail),
            supplementary.as_ref(),
        ) {
            info!(provider, snapshot_id = id, "not_connected snapshot stored");
        }
        info!(provider, "connector not connected: {detail}");
        return;
    }

    let result = tokio::time::timeout(FETCH_TIMEOUT, connector.fetch(http, now)).await;
    match result {
        Ok(Ok(values)) => {
            if let Some(id) = record_attempt(store, provider, now, "ok", None, Some(&values)) {
                info!(provider, snapshot_id = id, "snapshot stored");
            }
        }
        Ok(Err(err)) => {
            let message = err.to_string();
            let outcome = if err.kind == ErrorKind::NotConnected {
                "not_connected"
            } else {
                "failed"
            };
            let supplementary = fetch_supplementary(connector, http, now).await;
            if let Some(id) = record_attempt(
                store,
                provider,
                now,
                outcome,
                Some(&message),
                supplementary.as_ref(),
            ) {
                info!(
                    provider,
                    snapshot_id = id,
                    outcome,
                    "failure snapshot stored"
                );
            }
            if outcome == "not_connected" {
                info!(provider, "connector not connected: {message}");
            } else {
                warn!(provider, "fetch failed: {message}");
            }
        }
        Err(_) => {
            let message = format!("fetch timed out after {}s", FETCH_TIMEOUT.as_secs());
            let supplementary = fetch_supplementary(connector, http, now).await;
            if let Some(id) = record_attempt(
                store,
                provider,
                now,
                "failed",
                Some(&message),
                supplementary.as_ref(),
            ) {
                info!(
                    provider,
                    snapshot_id = id,
                    outcome = "failed",
                    "timeout snapshot stored"
                );
            }
            warn!(provider, "fetch failed: {message}");
        }
    }
}

/// Run one snapshot of every connector and append the outcome to the history.
pub async fn run_cycle(
    store: &Store,
    connectors: &[Arc<dyn Connector>],
    http: &reqwest::Client,
    now: DateTime<Utc>,
) {
    for connector in connectors {
        run_connector(store, connector.as_ref(), http, now).await;
    }
}

/// Run a cycle immediately, then every `interval`, forever.
pub async fn run_loop(
    store: Arc<Store>,
    registry: Arc<Registry>,
    http: reqwest::Client,
    interval: Duration,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        // Read each time, so changes made in the app apply without a restart.
        run_cycle(&store, &registry.active(), &http, Utc::now()).await;
    }
}
