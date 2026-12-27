//! The Home Assistant sync: once per interval, per configured instance, read the mapped
//! entities, store a snapshot and today's values, then fill the finished days from the
//! long-term statistics. Read only.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Months, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use lios_connector_sdk::{ConnectorError, ErrorKind, ReadingState};
use lios_connectors::ha::{self, HaEndpoint, ReadOptions, StatisticsSession, Values};
use serde_json::json;
use tokio::sync::oneshot;
use tracing::{info, warn};

use crate::connectors::{Instance, Registry, HOME_ASSISTANT};
use crate::home_store::{CHARGED, ODOMETER, SOLAR};
use crate::store::Store;

const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Days read from the statistics per request.
const PAGE_DAYS: u64 = 31;
/// The recorder writes an hour's statistics shortly after it ends.
const SETTLE_HOURS: i64 = 2;
const RECHECK_WAIT: Duration = Duration::from_secs(20);

pub fn source_key(instance: &str) -> String {
    format!("ha:{instance}")
}

pub struct HomeService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    http: reqwest::Client,
    tz: Tz,
    sensor_stale: Duration,
    /// Why the last backfill of an instance failed.
    history_errors: Mutex<HashMap<String, String>>,
    /// Reading and backfilling are locked apart, so a check after a settings change
    /// does not wait for a long first backfill.
    syncing: tokio::sync::Mutex<()>,
    backfilling: tokio::sync::Mutex<()>,
}

/// An instance that was read, for the backfill.
struct Reached {
    instance: Instance,
    endpoint: HaEndpoint,
}

impl HomeService {
    pub fn new(
        registry: Arc<Registry>,
        store: Arc<Store>,
        http: reqwest::Client,
        tz: Tz,
        sensor_stale: Duration,
    ) -> Self {
        Self {
            registry,
            store,
            http,
            tz,
            sensor_stale,
            history_errors: Default::default(),
            syncing: Default::default(),
            backfilling: Default::default(),
        }
    }

    pub fn history_error(&self, instance: &str) -> Option<String> {
        let errors = self.history_errors.lock().expect("mutex poisoned");
        errors.get(instance).cloned()
    }

    pub async fn run_loop(self: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            self.poll(Utc::now()).await;
        }
    }

    pub async fn poll(&self, now: DateTime<Utc>) {
        let reached = self.sync(now).await;
        self.backfill(&reached, now).await;
    }

    /// Sync now, after a settings change. Returns once the instances have a fresh
    /// status; the backfill carries on in the background.
    pub async fn recheck(self: Arc<Self>) {
        let (synced, wait) = oneshot::channel();
        tokio::spawn(async move {
            let now = Utc::now();
            let reached = self.sync(now).await;
            let _ = synced.send(());
            self.backfill(&reached, now).await;
        });
        let _ = tokio::time::timeout(RECHECK_WAIT, wait).await;
    }

    async fn sync(&self, now: DateTime<Utc>) -> Vec<Reached> {
        let _running = self.syncing.lock().await;
        let mut reached = Vec::new();
        if !self.registry.is_enabled(HOME_ASSISTANT) {
            return reached;
        }
        for instance in self.registry.instances() {
            if !instance.enabled {
                continue;
            }
            let source = source_key(&instance.name);
            let Some(endpoint) = instance.endpoint() else {
                self.record(
                    &source,
                    now,
                    "not_connected",
                    Some("the URL or token is not set"),
                    None,
                );
                continue;
            };
            let options = ReadOptions {
                tz: self.tz,
                now,
                sensor_stale: self.sensor_stale,
            };
            let read = ha::read(&self.http, &endpoint, &instance.roles, &options);
            let result = tokio::time::timeout(READ_TIMEOUT, read)
                .await
                .unwrap_or_else(|_| Err(ConnectorError::network("reading timed out")));
            match result {
                Ok(values) => {
                    let payload = json!({
                        "roles": instance.roles,
                        "car": values.car,
                        "solar": values.solar,
                    });
                    self.record(&source, now, "ok", None, Some(&payload));
                    if let Err(e) = self.keep_today(&source, &values, now) {
                        warn!(provider = %source, error = %e, "failed to store daily values");
                    }
                    info!(provider = %source, "home assistant read");
                    reached.push(Reached { instance, endpoint });
                }
                Err(e) => {
                    let outcome = if e.kind == ErrorKind::NotConnected {
                        "not_connected"
                    } else {
                        "failed"
                    };
                    warn!(provider = %source, "home assistant unavailable: {e}");
                    self.record(&source, now, outcome, Some(&e.to_string()), None);
                }
            }
        }
        reached
    }

    fn record(
        &self,
        source: &str,
        now: DateTime<Utc>,
        outcome: &str,
        error: Option<&str>,
        payload: Option<&serde_json::Value>,
    ) {
        if let Err(e) = self.store.record_home(source, now, outcome, error, payload) {
            warn!(provider = %source, error = %e, "failed to store snapshot");
        }
    }

    /// Only current readings are kept; a day without one stays missing.
    fn keep_today(
        &self,
        source: &str,
        values: &Values,
        now: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        let today = now.with_timezone(&self.tz).date_naive();
        let keep = |metric: &str, value: f64, unit: &str| {
            self.store
                .put_daily_value(source, metric, today, value, unit, "live")
        };
        if let Some(solar) = &values.solar {
            if let Some(kwh) = solar.today_kwh.current() {
                keep(SOLAR, *kwh, "kWh")?;
            }
        }
        if let Some(car) = &values.car {
            if let Some(kwh) = car.charged_today_kwh.current() {
                keep(CHARGED, *kwh, "kWh")?;
            }
            if car.odometer.state == ReadingState::Ok {
                if let (Some(value), Some(unit)) = (car.odometer.value, &car.odometer.unit) {
                    keep(ODOMETER, value, unit)?;
                }
            }
        }
        Ok(())
    }

    async fn backfill(&self, reached: &[Reached], now: DateTime<Utc>) {
        let _running = self.backfilling.lock().await;
        for Reached { instance, endpoint } in reached {
            let source = source_key(&instance.name);
            let entity = |role: &str| instance.roles.get(role).and_then(|ids| ids.first());
            let wanted: BTreeMap<&str, &String> = [
                (
                    SOLAR,
                    // The lifetime counter has no daily resets to trip over.
                    entity("solar_energy_total").or_else(|| entity("solar_energy_today")),
                ),
                (CHARGED, entity("car_charged_energy")),
            ]
            .into_iter()
            .filter_map(|(metric, id)| Some((metric, id?)))
            .collect();
            let mut failure = None;
            for (metric, id) in wanted {
                if let Err(e) = self
                    .backfill_metric(&source, metric, id, endpoint, now)
                    .await
                {
                    warn!(provider = %source, "history not read: {e}");
                    failure = Some(e);
                }
            }
            let mut errors = self.history_errors.lock().expect("mutex poisoned");
            match failure {
                Some(e) => errors.insert(instance.name.clone(), e),
                None => errors.remove(&instance.name),
            };
        }
    }

    /// Store the finished days not yet read from the statistics, a page at a time.
    async fn backfill_metric(
        &self,
        source: &str,
        metric: &str,
        entity_id: &str,
        endpoint: &HaEndpoint,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        let store = |e: rusqlite::Error| format!("store error: {e}");
        let remote = |e: ConnectorError| e.to_string();
        let settled = now - chrono::Duration::hours(SETTLE_HOURS);
        // The first day that is not finished yet.
        let end = settled.with_timezone(&self.tz).date_naive();
        let done = self
            .store
            .backfilled_through(source, metric, entity_id)
            .map_err(store)?;
        if done.is_some_and(|done| done.succ_opt().is_none_or(|next| next >= end)) {
            return Ok(());
        }
        let mut session = StatisticsSession::open(endpoint).await.map_err(remote)?;
        let from = match done.and_then(|d| d.succ_opt()) {
            Some(next) => Some(next),
            // How far the history goes back is the recorder's business: ask by month.
            None => {
                let epoch = Utc.with_ymd_and_hms(2000, 1, 1, 0, 0, 0).unwrap();
                let months = session
                    .statistics(entity_id, epoch, ha::day_start(end, self.tz), "month")
                    .await
                    .map_err(remote)?;
                months.first().map(|month| {
                    let date = month.start.with_timezone(&self.tz).date_naive();
                    // Its start is the month's first midnight in Home Assistant's zone.
                    date.checked_sub_months(Months::new(1)).unwrap_or(date)
                })
            }
        };
        // Nothing kept yet: ask again next time.
        let Some(mut from) = from else {
            session.close().await;
            return Ok(());
        };
        while from < end {
            let to: NaiveDate = from
                .checked_add_days(chrono::Days::new(PAGE_DAYS))
                .map_or(end, |to| to.min(end));
            let rows = session
                .statistics(
                    entity_id,
                    ha::day_start(from, self.tz),
                    ha::day_start(to, self.tz),
                    "hour",
                )
                .await
                .map_err(remote)?;
            let mut days: BTreeMap<NaiveDate, f64> = BTreeMap::new();
            for row in rows {
                if let Some(change) = row.change.filter(|c| c.is_finite()) {
                    *days
                        .entry(row.start.with_timezone(&self.tz).date_naive())
                        .or_default() += change;
                }
            }
            for (date, kwh) in days {
                if date >= from && date < to && kwh >= 0.0 {
                    let kwh = (kwh * 1000.0).round() / 1000.0;
                    self.store
                        .put_daily_value(source, metric, date, kwh, "kWh", "statistics")
                        .map_err(store)?;
                }
            }
            if let Some(last) = to.pred_opt() {
                self.store
                    .set_backfilled_through(source, metric, entity_id, last)
                    .map_err(store)?;
            }
            from = to;
        }
        session.close().await;
        Ok(())
    }
}
