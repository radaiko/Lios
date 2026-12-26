use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use lios_connector_sdk::{Connector, ErrorKind};
use tracing::{info, warn};

use crate::store::Store;

pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Run one snapshot of every connector and append the outcome to the history.
pub async fn run_cycle(
    store: &Store,
    connectors: &[Arc<dyn Connector>],
    http: &reqwest::Client,
    now: DateTime<Utc>,
) {
    for connector in connectors {
        let provider = connector.provider();
        let status = connector.connection();
        if !status.is_ready() {
            let detail = status.detail.unwrap_or_else(|| "not connected".to_string());
            if let Err(e) = store.record(provider, now, "not_connected", Some(&detail), None) {
                warn!(provider, error = %e, "failed to record snapshot");
            }
            info!(provider, "connector not connected: {detail}");
            continue;
        }
        let result = tokio::time::timeout(FETCH_TIMEOUT, connector.fetch(http, now)).await;
        match result {
            Ok(Ok(values)) => match store.record(provider, now, "ok", None, Some(&values)) {
                Ok(id) => {
                    if !values.daily.is_empty() {
                        if let Err(e) = store.upsert_daily(provider, &values.daily) {
                            warn!(provider, error = %e, "failed to store daily usage");
                        }
                    }
                    if let Some(window) = &values.daily_window {
                        if let Err(e) =
                            store.upsert_daily_coverage(provider, &window.from, &window.to)
                        {
                            warn!(provider, error = %e, "failed to store daily coverage");
                        }
                    }
                    info!(provider, snapshot_id = id, "snapshot stored");
                }
                Err(e) => warn!(provider, error = %e, "failed to store snapshot"),
            },
            Ok(Err(err)) => {
                let message = err.to_string();
                let outcome = if err.kind == ErrorKind::NotConnected {
                    "not_connected"
                } else {
                    "failed"
                };
                if let Err(e) = store.record(provider, now, outcome, Some(&message), None) {
                    warn!(provider, error = %e, "failed to record failure");
                }
                if outcome == "not_connected" {
                    info!(provider, "connector not connected: {message}");
                } else {
                    warn!(provider, "fetch failed: {message}");
                }
            }
            Err(_) => {
                let message = format!("fetch timed out after {}s", FETCH_TIMEOUT.as_secs());
                if let Err(e) = store.record(provider, now, "failed", Some(&message), None) {
                    warn!(provider, error = %e, "failed to record timeout");
                }
                warn!(provider, "fetch failed: {message}");
            }
        }
    }
}

/// Run a cycle immediately, then every `interval`, forever.
pub async fn run_loop(
    store: Arc<Store>,
    connectors: Vec<Arc<dyn Connector>>,
    http: reqwest::Client,
    interval: Duration,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        run_cycle(&store, &connectors, &http, Utc::now()).await;
    }
}
