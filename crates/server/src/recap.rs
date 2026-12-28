//! "How was my month / year": computed on demand from the stored history. Days, months and
//! years are those of `LIOS_TZ`.
//!
//! Every item says how much to trust it: `ok`, `partial` (recorded for a part of the
//! period only) or `no_data`. A value that was never stored is `null`, never 0. Mail,
//! documents, news and calendar are counts only; no query here reads their content.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Datelike, Days, Months, NaiveDate, Utc};
use chrono_tz::Tz;
use lios_connectors::ha::day_start;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::{authorize, AppState};
use crate::connectors::{
    Registry, APPLE_HEALTH, CALENDAR_CALDAV, CALENDAR_IPHONE, HOME_ASSISTANT, NEWS,
};
use crate::health::{HEALTH_KIND, WEIGHT_METRIC};
use crate::health_insights::{self as insights, SLEEP_METRICS, STEPS_METRIC};
use crate::home::source_key;
use crate::home_store::{CHARGED, ODOMETER, SOLAR};
use crate::infra_config::{Setup, INFRA};
use crate::store::{HealthMeasurement, Store};

fn digits(text: &str, len: usize) -> Option<&str> {
    (text.len() == len && text.bytes().all(|b| b.is_ascii_digit())).then_some(text)
}

/// A first or last weigh-in this far inside the period still stands for its start or end.
const WEIGHT_EDGE_DAYS: i64 = 7;
const KM_PER_MILE: f64 = 1.609_344;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Month,
    Year,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub kind: Kind,
    pub from: NaiveDate,
}

impl Period {
    pub fn containing(kind: Kind, date: NaiveDate) -> Self {
        let month = match kind {
            Kind::Month => date.month(),
            Kind::Year => 1,
        };
        let from = NaiveDate::from_ymd_opt(date.year(), month, 1).unwrap_or(date);
        Self { kind, from }
    }

    /// `2026-12` for a month, `2026` for a year.
    pub fn parse(kind: Kind, value: &str) -> Option<Self> {
        let (year, month) = match kind {
            Kind::Month => {
                let (year, month) = value.split_once('-')?;
                (year, digits(month, 2)?.parse().ok()?)
            }
            Kind::Year => (value, 1),
        };
        let year = digits(year, 4)?.parse().ok()?;
        let from = NaiveDate::from_ymd_opt(year, month, 1)?;
        Some(Self { kind, from })
    }

    pub fn value(&self) -> String {
        match self.kind {
            Kind::Month => self.from.format("%Y-%m").to_string(),
            Kind::Year => self.from.format("%Y").to_string(),
        }
    }

    fn step(&self) -> Months {
        Months::new(match self.kind {
            Kind::Month => 1,
            Kind::Year => 12,
        })
    }

    fn next(&self) -> Self {
        Self {
            from: self.from + self.step(),
            ..*self
        }
    }

    fn previous(&self) -> Self {
        Self {
            from: self.from - self.step(),
            ..*self
        }
    }

    /// The last day.
    pub fn to(&self) -> NaiveDate {
        self.next().from - Days::new(1)
    }
}

/// What is switched on now. A period that misses one of these says so: another source
/// that did answer must not pass the figure off as complete.
#[derive(Debug, Default, Clone)]
pub struct Sources {
    /// Apple Health; its figures are hidden when off.
    pub health: bool,
    /// Mail accounts by name.
    pub mail: Vec<String>,
    /// News feeds by address.
    pub news: Vec<String>,
    /// Keys in `daily_values`, per mapped value.
    pub solar: Vec<String>,
    pub charged: Vec<String>,
    pub odometer: Vec<String>,
    pub calendar: Vec<String>,
    /// Infrastructure connectors that are set up.
    pub infra: Vec<String>,
}

impl Sources {
    fn configured(registry: &Registry, health: bool) -> Self {
        let instances: Vec<_> = registry
            .instances()
            .into_iter()
            .filter(|i| i.enabled && registry.is_enabled(HOME_ASSISTANT))
            .collect();
        let mapped = |roles: &[&str]| {
            instances
                .iter()
                .filter(|i| {
                    let set = |role: &&str| i.roles.get(*role).is_some_and(|ids| !ids.is_empty());
                    roles.iter().any(set)
                })
                .map(|i| source_key(&i.name))
                .collect()
        };
        let news = if registry.is_enabled(NEWS) {
            registry.news_feeds()
        } else {
            Vec::new()
        };
        let calendar = [
            (CALENDAR_IPHONE, registry.is_enabled(CALENDAR_IPHONE)),
            (CALENDAR_CALDAV, registry.caldav().is_some()),
        ];
        Self {
            health,
            mail: registry.mail().accounts,
            news: news.into_iter().map(|feed| feed.url).collect(),
            solar: mapped(&["solar_energy_today", "solar_energy_total"]),
            charged: mapped(&["car_charged_energy"]),
            odometer: mapped(&["car_odometer"]),
            calendar: calendar
                .into_iter()
                .filter(|(_, on)| *on)
                .map(|(id, _)| id.to_string())
                .collect(),
            infra: INFRA
                .iter()
                .filter(|id| matches!(registry.infra_setup(id), Setup::Ready { .. }))
                .map(|id| id.to_string())
                .collect(),
        }
    }
}

/// The days of a period that have begun.
struct Span {
    from: NaiveDate,
    /// Today for the current period, else the last day.
    through: NaiveDate,
    current: bool,
    today: NaiveDate,
    tz: Tz,
}

impl Span {
    fn contains(&self, date: NaiveDate) -> bool {
        date >= self.from && date <= self.through
    }

    fn days(&self) -> u64 {
        (self.through - self.from).num_days().max(0) as u64 + 1
    }

    fn date(&self, at: DateTime<Utc>) -> NaiveDate {
        at.with_timezone(&self.tz).date_naive()
    }

    /// `[start, end)` as instants.
    fn instants(&self) -> (DateTime<Utc>, DateTime<Utc>) {
        (
            day_start(self.from, self.tz),
            day_start(self.through + Days::new(1), self.tz),
        )
    }
}

fn day_text(date: NaiveDate) -> String {
    date.format("%-d %b %Y").to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Coverage {
    Ok,
    Partial,
    #[default]
    NoData,
}

/// The state of one item with the reason for it.
#[derive(Debug, Default, Serialize)]
struct Status {
    state: Coverage,
    reason: Option<String>,
}

impl Status {
    fn no_data(reason: impl Into<String>) -> Self {
        Self {
            state: Coverage::NoData,
            reason: Some(reason.into()),
        }
    }

    /// `ok` without reasons to doubt the value, else `partial` with all of them.
    fn of(reasons: Vec<String>) -> Self {
        Self {
            state: if reasons.is_empty() {
                Coverage::Ok
            } else {
                Coverage::Partial
            },
            reason: (!reasons.is_empty()).then(|| reasons.join("; ")),
        }
    }

    /// For values with one reading per day.
    fn days(recorded: u64, span: &Span) -> Self {
        let expected = span.days();
        Self::of(if recorded < expected {
            vec![format!("recorded on {recorded} of {expected} days")]
        } else {
            Vec::new()
        })
    }
}

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

/// A table that does not exist holds no data.
fn optional<T: Default>(result: Result<T, rusqlite::Error>) -> Result<T, rusqlite::Error> {
    match result {
        Err(e) if e.to_string().contains("no such table") => Ok(T::default()),
        other => other,
    }
}

/// Rows of a read-only query.
fn rows<T>(
    store: &Store,
    sql: &str,
    params: impl rusqlite::Params,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, rusqlite::Error> {
    let conn = store.conn.lock().expect("store mutex poisoned");
    optional(conn.prepare(sql).and_then(|mut stmt| {
        let rows = stmt.query_map(params, map)?;
        rows.collect()
    }))
}

fn parse_at(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// The first day anything the recap shows was stored for.
fn earliest(store: &Store, tz: Tz) -> Result<Option<NaiveDate>, rusqlite::Error> {
    let local = |at: DateTime<Utc>| at.with_timezone(&tz).date_naive();
    let mut found: Vec<NaiveDate> = Vec::new();
    for sql in [
        "SELECT MIN(date) FROM daily_values",
        "SELECT MIN(date) FROM documents_daily",
        "SELECT MIN(date) FROM calendar_daily",
        "SELECT MIN(date) FROM infra_daily",
    ] {
        let dates = rows(store, sql, [], |row| row.get::<_, Option<String>>(0))?;
        found.extend(
            dates
                .into_iter()
                .flatten()
                .filter_map(|d| d.parse::<NaiveDate>().ok()),
        );
    }
    for sql in [
        "SELECT MIN(fetched_at) FROM snapshots
         WHERE provider = 'openrouter' AND outcome = 'ok' AND payload IS NOT NULL",
        "SELECT MIN(measured_at) FROM health_measurements",
    ] {
        let times = rows(store, sql, [], |row| row.get::<_, Option<String>>(0))?;
        let times = times.into_iter().flatten();
        found.extend(times.filter_map(|t| parse_at(&t)).map(local));
    }
    for sql in [
        "SELECT MIN(fetched_at) FROM mail_items",
        "SELECT MIN(first_seen_at) FROM news_items",
    ] {
        let times = rows(store, sql, [], |row| row.get::<_, Option<i64>>(0))?;
        let times = times.into_iter().flatten();
        found.extend(times.filter_map(DateTime::from_timestamp_millis).map(local));
    }
    Ok(found.into_iter().min())
}

// Money

#[derive(Debug, Default, Serialize)]
struct Spend {
    #[serde(flatten)]
    status: Status,
    amount: Option<f64>,
    currency: Option<&'static str>,
    approximate: bool,
    /// The readings the amount is the difference of.
    baseline_at: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
}

/// OpenRouter's lifetime total at the end of the period less the one at its start.
fn ai_spend(store: &Store, span: &Span) -> Result<Spend, rusqlite::Error> {
    let none = |reason: &str| Spend {
        status: Status::no_data(reason),
        ..Spend::default()
    };
    let points = optional(store.usage_points("openrouter"))?;
    let (start, end) = span.instants();
    let before = points.iter().rposition(|(at, _)| *at < start);
    let after = points.partition_point(|(at, _)| *at < end);
    let first = before.unwrap_or_else(|| points.partition_point(|(at, _)| *at < start));
    // At least one reading inside the period, and another one to compare it with.
    let inside = points[..after].last().is_some_and(|(at, _)| *at >= start);
    if !inside || after - first < 2 {
        return Ok(none("no OpenRouter readings stored for this period"));
    }
    let used = &points[first..after];
    let (baseline_at, _) = used[0];
    let (until, _) = used[used.len() - 1];

    let mut reasons = Vec::new();
    let mut amount = 0.0;
    for pair in used.windows(2) {
        let step = pair[1].1 - pair[0].1;
        if step >= 0.0 {
            amount += step;
        } else if reasons.is_empty() {
            reasons.push("the account total went down once (another key?)".to_string());
        }
    }
    let day = chrono::Duration::days(1);
    if baseline_at < start - day {
        reasons.push(format!(
            "includes spend since {}",
            day_text(span.date(baseline_at))
        ));
    } else if baseline_at >= start + day {
        reasons.push(format!("counted from {}", day_text(span.date(baseline_at))));
    }
    // A running period is complete up to now; a finished one up to its end.
    let last_expected = if span.current {
        day_start(span.today, span.tz)
    } else {
        end - day
    };
    if until < last_expected {
        reasons.push(format!("last reading {}", day_text(span.date(until))));
    }
    Ok(Spend {
        approximate: baseline_at != start || !reasons.is_empty(),
        status: Status::of(reasons),
        amount: Some(round(amount, 6)),
        currency: Some("usd"),
        baseline_at: Some(baseline_at),
        until: Some(until),
    })
}

// Health and energy

#[derive(Debug, Serialize)]
struct Point {
    date: NaiveDate,
    value: f64,
}

#[derive(Debug, Default, Serialize)]
struct Weight {
    #[serde(flatten)]
    status: Status,
    unit: Option<&'static str>,
    start: Option<Point>,
    end: Option<Point>,
    delta: Option<f64>,
    /// The last weigh-in of each day with one.
    series: Vec<Point>,
}

#[derive(Debug, Default, Serialize)]
struct Steps {
    #[serde(flatten)]
    status: Status,
    total: Option<i64>,
    /// Per recorded day; today is left out while there are full days.
    average: Option<i64>,
    days: u64,
}

#[derive(Debug, Default, Serialize)]
struct Sleep {
    #[serde(flatten)]
    status: Status,
    average_minutes: Option<i64>,
    nights: u64,
}

/// A sum of one value per day.
#[derive(Debug, Default, Serialize)]
struct Energy {
    #[serde(flatten)]
    status: Status,
    total_kwh: Option<f64>,
    days: u64,
}

fn samples(store: &Store, metric: &str) -> Result<Vec<HealthMeasurement>, rusqlite::Error> {
    optional(store.health_measurements(HEALTH_KIND, metric))
}

fn weight(store: &Store, span: &Span) -> Result<Weight, rusqlite::Error> {
    let mut per_day = BTreeMap::new();
    // Oldest first, so the last one of a day wins.
    for m in samples(store, WEIGHT_METRIC)? {
        let date = span.date(m.measured_at);
        if span.contains(date) {
            per_day.insert(date, round(m.value, 2));
        }
    }
    let point = |(date, value): (&NaiveDate, &f64)| Point {
        date: *date,
        value: *value,
    };
    let (Some(start), Some(end)) = (
        per_day.first_key_value().map(point),
        per_day.last_key_value().map(point),
    ) else {
        return Ok(Weight {
            status: Status::no_data("no weigh-in in this period"),
            ..Weight::default()
        });
    };
    let mut reasons = Vec::new();
    let delta = (per_day.len() > 1).then(|| round(end.value - start.value, 2));
    if delta.is_none() {
        reasons.push("only one day with a weigh-in".to_string());
    } else if (start.date - span.from).num_days() > WEIGHT_EDGE_DAYS
        || (span.through - end.date).num_days() > WEIGHT_EDGE_DAYS
    {
        reasons.push(format!(
            "weigh-ins only from {} to {}",
            day_text(start.date),
            day_text(end.date)
        ));
    }
    Ok(Weight {
        status: Status::of(reasons),
        unit: Some("kg"),
        start: Some(start),
        end: Some(end),
        delta,
        series: per_day.iter().map(point).collect(),
    })
}

fn steps(store: &Store, span: &Span) -> Result<Steps, rusqlite::Error> {
    let mut per_day: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    for sample in samples(store, STEPS_METRIC)? {
        let date = span.date(sample.measured_at);
        if span.contains(date) {
            *per_day.entry(date).or_default() += sample.value.round() as i64;
        }
    }
    if per_day.is_empty() {
        return Ok(Steps {
            status: Status::no_data("no steps recorded in this period"),
            ..Steps::default()
        });
    }
    let total: i64 = per_day.values().sum();
    let days = per_day.len() as u64;
    let today = per_day.get(&span.today).filter(|_| days > 1);
    let (sum, count) = match today {
        Some(steps) => (total - steps, days - 1),
        None => (total, days),
    };
    Ok(Steps {
        status: Status::days(days, span),
        total: Some(total),
        average: Some((sum as f64 / count as f64).round() as i64),
        days,
    })
}

/// A night counts for the day it ends on.
fn sleep(store: &Store, span: &Span) -> Result<Sleep, rusqlite::Error> {
    let (start, end) = span.instants();
    let mut all = Vec::new();
    for metric in SLEEP_METRICS {
        all.extend(samples(store, metric)?);
    }
    // Whole nights: one that ends on the first day began before it, and one begun on the
    // last day's evening must not be cut into a short night of that day.
    let day = chrono::Duration::days(1);
    all.retain(|m| m.measured_at >= start - day * 2 && m.measured_at < end + day);
    let nights: Vec<i64> = insights::nights(&all, span.tz)
        .into_iter()
        .filter(|n| span.contains(n.date))
        .map(|n| n.asleep_minutes)
        .collect();
    let count = nights.len() as u64;
    if count == 0 {
        return Ok(Sleep {
            status: Status::no_data("no sleep recorded in this period"),
            ..Sleep::default()
        });
    }
    Ok(Sleep {
        status: Status::days(count, span),
        average_minutes: Some((nights.iter().sum::<i64>() as f64 / count as f64).round() as i64),
        nights: count,
    })
}

struct Reading {
    source: String,
    date: NaiveDate,
    value: f64,
    unit: String,
}

/// The stored days of one metric up to `through`, by source and date.
fn daily(store: &Store, metric: &str, through: NaiveDate) -> Result<Vec<Reading>, rusqlite::Error> {
    let found = rows(
        store,
        "SELECT source, date, value, unit FROM daily_values
         WHERE metric = ?1 AND date <= ?2 ORDER BY source, date",
        params![metric, through.to_string()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    Ok(found
        .into_iter()
        .filter_map(|(source, date, value, unit)| {
            Some(Reading {
                date: date.parse().ok()?,
                source,
                value,
                unit,
            })
        })
        .collect())
}

/// Whether a switched on source that recorded before has nothing in the period.
fn silent(active: &[String], earlier: &BTreeSet<String>, inside: impl Fn(&String) -> bool) -> bool {
    active.iter().any(|s| earlier.contains(s) && !inside(s))
}

/// Summed over all sources; partial when one of them misses days.
fn energy(
    store: &Store,
    metric: &str,
    span: &Span,
    active: &[String],
    none: &str,
) -> Result<Energy, rusqlite::Error> {
    let mut total = 0.0;
    let mut dates = BTreeSet::new();
    let mut per_source: BTreeMap<String, u64> = BTreeMap::new();
    let mut earlier = BTreeSet::new();
    for reading in daily(store, metric, span.through)? {
        if !span.contains(reading.date) {
            earlier.insert(reading.source);
        } else {
            total += reading.value;
            dates.insert(reading.date);
            *per_source.entry(reading.source).or_default() += 1;
        }
    }
    let Some(fewest) = per_source.values().min().copied() else {
        return Ok(Energy {
            status: Status::no_data(none),
            ..Energy::default()
        });
    };
    let days = dates.len() as u64;
    let mut status = Status::days(days, span);
    if silent(active, &earlier, |s| per_source.contains_key(s)) {
        status = Status::of(vec!["a source recorded nothing in this period".to_string()]);
    } else if status.state == Coverage::Ok && fewest < span.days() {
        status = Status::of(vec!["not every source has every day".to_string()]);
    }
    Ok(Energy {
        status,
        total_kwh: Some(round(total, 2)),
        days,
    })
}

// Car

#[derive(Debug, Default, Serialize)]
struct Distance {
    #[serde(flatten)]
    status: Status,
    value: Option<f64>,
    unit: Option<String>,
}

/// The last odometer reading of the period less the one before it, per car.
fn distance(store: &Store, span: &Span, active: &[String]) -> Result<Distance, rusqlite::Error> {
    let mut cars: BTreeMap<String, Vec<Reading>> = BTreeMap::new();
    for reading in daily(store, ODOMETER, span.through)? {
        cars.entry(reading.source.clone())
            .or_default()
            .push(reading);
    }
    let mut found: Vec<(f64, String)> = Vec::new();
    let mut reasons = BTreeSet::new();
    let mut seen = false;
    for mut readings in cars.into_values() {
        let Some(last) = readings.last() else {
            continue;
        };
        if last.date < span.from {
            if active.contains(&last.source) {
                reasons.insert("a car recorded nothing in this period".to_string());
            }
            continue;
        }
        seen = true;
        let (end_date, end, unit) = (last.date, last.value, last.unit.clone());
        readings.retain(|r| r.unit == unit);
        let inside = readings.partition_point(|r| r.date < span.from);
        // The reading before the period, else the first one in it.
        let base = &readings[inside.saturating_sub(1)];
        if base.date == end_date {
            reasons.insert("only one odometer reading".to_string());
            continue;
        }
        if end < base.value {
            reasons.insert("the odometer went backwards".to_string());
            continue;
        }
        let eve = span.from - Days::new(1);
        if base.date < eve {
            reasons.insert(format!("includes driving since {}", day_text(base.date)));
        } else if base.date > eve {
            reasons.insert(format!("counted from {}", day_text(base.date)));
        }
        if end_date < span.through - Days::new(1) {
            reasons.insert(format!("last reading {}", day_text(end_date)));
        }
        found.push((end - base.value, unit));
    }
    let Some((_, unit)) = found.first().cloned() else {
        let reason = match reasons.into_iter().next() {
            Some(reason) if seen => reason,
            _ => "no odometer readings in this period".to_string(),
        };
        return Ok(Distance {
            status: Status::no_data(reason),
            ..Distance::default()
        });
    };
    let total = found
        .iter()
        .map(|(value, other)| match (other.as_str(), unit.as_str()) {
            ("mi", "km") => value * KM_PER_MILE,
            ("km", "mi") => value / KM_PER_MILE,
            _ => *value,
        })
        .sum::<f64>();
    Ok(Distance {
        status: Status::of(reasons.into_iter().collect()),
        value: Some(round(total, 1)),
        unit: Some(unit),
    })
}

// Activity: counts only.

#[derive(Debug, Default, Serialize)]
struct Mail {
    #[serde(flatten)]
    status: Status,
    total: Option<u64>,
    important: Option<u64>,
    action_needed: Option<u64>,
    fyi: Option<u64>,
    newsletter: Option<u64>,
    unclassified: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
struct Documents {
    #[serde(flatten)]
    status: Status,
    new: Option<u64>,
    needs_action: Option<u64>,
}

#[derive(Debug, Serialize)]
struct CalendarSource {
    source: String,
    events: u64,
    days: u64,
}

#[derive(Debug, Default, Serialize)]
struct Calendar {
    #[serde(flatten)]
    status: Status,
    /// Kept apart: two sources often hold the same events.
    sources: Vec<CalendarSource>,
}

#[derive(Debug, Default, Serialize)]
struct News {
    #[serde(flatten)]
    status: Status,
    new: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
struct Infrastructure {
    #[serde(flatten)]
    status: Status,
    /// Days with a failure or a warning.
    problem_days: Option<u64>,
    failed_days: Option<u64>,
    recorded_days: u64,
}

/// Why the counts of a period may miss something: recording began inside it, or the last
/// successful read is older than its end.
fn gaps(span: &Span, first: Option<NaiveDate>, last_read: Option<NaiveDate>) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(first) = first.filter(|d| *d > span.from) {
        reasons.push(format!("recorded from {}", day_text(first)));
    }
    if let Some(last) = last_read.filter(|d| *d < span.through) {
        reasons.push(format!("not read since {}", day_text(last)));
    }
    reasons
}

fn scalar<T: rusqlite::types::FromSql>(
    store: &Store,
    sql: &str,
) -> Result<Option<T>, rusqlite::Error> {
    let found = rows(store, sql, [], |row| row.get::<_, Option<T>>(0))?;
    Ok(found.into_iter().next().flatten())
}

/// The local day of a stored Unix-millisecond timestamp.
fn millis_day(store: &Store, sql: &str, span: &Span) -> Result<Option<NaiveDate>, rusqlite::Error> {
    Ok(scalar::<i64>(store, sql)?
        .and_then(DateTime::from_timestamp_millis)
        .map(|at| span.date(at)))
}

/// The oldest of the last successful reads of the sources that are on, and whether one was
/// never read. With none on, the newest read of all says when recording stopped.
fn last_reads(
    store: &Store,
    span: &Span,
    active: &[String],
    one: &str,
    newest: &str,
) -> Result<(Option<NaiveDate>, bool), rusqlite::Error> {
    if active.is_empty() {
        return Ok((millis_day(store, newest, span)?, false));
    }
    let mut oldest = None;
    let mut never = false;
    for source in active {
        let found = rows(store, one, [source], |row| row.get::<_, Option<i64>>(0))?;
        match found
            .into_iter()
            .next()
            .flatten()
            .and_then(DateTime::from_timestamp_millis)
        {
            Some(at) => {
                let day = span.date(at);
                oldest = Some(oldest.map_or(day, |other: NaiveDate| other.min(day)));
            }
            None => never = true,
        }
    }
    Ok((oldest, never))
}

fn mail(store: &Store, span: &Span, active: &[String]) -> Result<Mail, rusqlite::Error> {
    let (start, end) = span.instants();
    let buckets = rows(
        store,
        "SELECT bucket, COUNT(*) FROM mail_items
         WHERE fetched_at >= ?1 AND fetched_at < ?2 GROUP BY bucket",
        params![start.timestamp_millis(), end.timestamp_millis()],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, u64>(1)?)),
    )?;
    if buckets.is_empty() {
        return Ok(Mail {
            status: Status::no_data("no mail recorded in this period"),
            ..Mail::default()
        });
    }
    let count = |name: &str| {
        let of = buckets.iter().filter(|(b, _)| b.as_deref() == Some(name));
        of.map(|(_, n)| n).sum::<u64>()
    };
    let total: u64 = buckets.iter().map(|(_, n)| n).sum();
    let named = [
        count("important"),
        count("action_needed"),
        count("fyi"),
        count("newsletter"),
    ];
    let first = millis_day(store, "SELECT MIN(fetched_at) FROM mail_items", span)?;
    let (read, never) = last_reads(
        store,
        span,
        active,
        "SELECT last_success_at FROM mail_sync WHERE account = ?1",
        "SELECT MAX(last_success_at) FROM mail_sync",
    )?;
    let mut reasons = gaps(span, first, read);
    if never {
        reasons.push("an account was never read".to_string());
    }
    Ok(Mail {
        status: Status::of(reasons),
        total: Some(total),
        important: Some(named[0]),
        action_needed: Some(named[1]),
        fyi: Some(named[2]),
        newsletter: Some(named[3]),
        unclassified: Some(total - named.iter().sum::<u64>()),
    })
}

fn documents(store: &Store, span: &Span) -> Result<Documents, rusqlite::Error> {
    let range = params![span.from.to_string(), span.through.to_string()];
    let found = rows(
        store,
        "SELECT COUNT(*), COALESCE(SUM(new), 0), COALESCE(SUM(needs_action), 0)
         FROM documents_daily WHERE date >= ?1 AND date <= ?2",
        range,
        |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
            ))
        },
    )?;
    let Some((_, new, needs_action)) = found.into_iter().next().filter(|f| f.0 > 0) else {
        return Ok(Documents {
            status: Status::no_data("no new document recorded in this period"),
            ..Documents::default()
        });
    };
    let first = scalar::<String>(store, "SELECT MIN(date) FROM documents_daily")?
        .and_then(|d| d.parse().ok());
    let read = millis_day(store, "SELECT last_success_at FROM documents_sync", span)?;
    let mut reasons = gaps(span, first, read);
    let (start, end) = span.instants();
    let unjudged = rows(
        store,
        "SELECT COUNT(*) FROM documents
         WHERE needs_action IS NULL AND first_seen_at >= ?1 AND first_seen_at < ?2",
        params![start.timestamp_millis(), end.timestamp_millis()],
        |row| row.get::<_, u64>(0),
    )?
    .first()
    .copied()
    .unwrap_or(0);
    if unjudged > 0 {
        reasons.push(format!("{unjudged} not checked for action"));
    }
    Ok(Documents {
        status: Status::of(reasons),
        new: Some(new),
        // Nothing found while some were never checked is not "none".
        needs_action: (needs_action > 0 || unjudged == 0).then_some(needs_action),
    })
}

/// The sources with a day stored before the period.
fn sources_before(
    store: &Store,
    sql: &str,
    span: &Span,
) -> Result<BTreeSet<String>, rusqlite::Error> {
    let found = rows(store, sql, [span.from.to_string()], |row| row.get(0))?;
    Ok(found.into_iter().collect())
}

fn calendar(store: &Store, span: &Span, active: &[String]) -> Result<Calendar, rusqlite::Error> {
    let sources = rows(
        store,
        "SELECT source, SUM(events), COUNT(*) FROM calendar_daily
         WHERE date >= ?1 AND date <= ?2 GROUP BY source ORDER BY source",
        params![span.from.to_string(), span.through.to_string()],
        |row| {
            Ok(CalendarSource {
                source: row.get(0)?,
                events: row.get(1)?,
                days: row.get(2)?,
            })
        },
    )?;
    // The best covered source says how much of the period is known.
    let Some(days) = sources.iter().map(|s| s.days).max() else {
        return Ok(Calendar {
            status: Status::no_data("no calendar days recorded in this period"),
            ..Calendar::default()
        });
    };
    let mut status = Status::days(days, span);
    let earlier = sources_before(
        store,
        "SELECT DISTINCT source FROM calendar_daily WHERE date < ?1",
        span,
    )?;
    if silent(active, &earlier, |id| {
        sources.iter().any(|s| s.source == *id)
    }) {
        status = Status::of(vec!["a source recorded nothing in this period".to_string()]);
    } else if status.state == Coverage::Ok && sources.iter().any(|s| s.days < span.days()) {
        status = Status::of(vec!["not every source has every day".to_string()]);
    }
    Ok(Calendar { status, sources })
}

fn news(store: &Store, span: &Span, active: &[String]) -> Result<News, rusqlite::Error> {
    let (start, end) = span.instants();
    let new = rows(
        store,
        "SELECT COUNT(*) FROM news_items WHERE first_seen_at >= ?1 AND first_seen_at < ?2",
        params![start.timestamp_millis(), end.timestamp_millis()],
        |row| row.get::<_, u64>(0),
    )?
    .first()
    .copied()
    .unwrap_or(0);
    if new == 0 {
        return Ok(News {
            status: Status::no_data("no articles recorded in this period"),
            ..News::default()
        });
    }
    let first = millis_day(store, "SELECT MIN(first_seen_at) FROM news_items", span)?;
    let (read, never) = last_reads(
        store,
        span,
        active,
        "SELECT last_success_at FROM news_feeds WHERE url = ?1",
        "SELECT MAX(last_success_at) FROM news_feeds",
    )?;
    let mut reasons = gaps(span, first, read);
    if never {
        reasons.push("a feed was never read".to_string());
    }
    Ok(News {
        status: Status::of(reasons),
        new: Some(new),
    })
}

fn infrastructure(
    store: &Store,
    span: &Span,
    active: &[String],
) -> Result<Infrastructure, rusqlite::Error> {
    let range = [span.from.to_string(), span.through.to_string()];
    let days = rows(
        store,
        "SELECT SUM(failed), SUM(warning) FROM infra_daily
         WHERE date >= ?1 AND date <= ?2 GROUP BY date",
        range.clone(),
        |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
    )?;
    if days.is_empty() {
        return Ok(Infrastructure {
            status: Status::no_data("no infrastructure days recorded in this period"),
            ..Infrastructure::default()
        });
    }
    let recorded = days.len() as u64;
    let per_source: BTreeMap<String, u64> = rows(
        store,
        "SELECT source, COUNT(*) FROM infra_daily
         WHERE date >= ?1 AND date <= ?2 GROUP BY source",
        range,
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    .into_iter()
    .collect();
    // A source that is set up and has no row at all has never been read.
    let ever: BTreeSet<String> = rows(
        store,
        "SELECT DISTINCT source FROM infra_daily",
        [],
        |row| row.get(0),
    )?
    .into_iter()
    .collect();
    let earlier = sources_before(
        store,
        "SELECT DISTINCT source FROM infra_daily WHERE date < ?1",
        span,
    )?;
    let mut status = Status::days(recorded, span);
    if silent(active, &earlier, |id| per_source.contains_key(id))
        || active.iter().any(|id| !ever.contains(id))
    {
        status = Status::of(vec!["a source recorded nothing in this period".to_string()]);
    } else if status.state == Coverage::Ok && per_source.values().any(|n| *n < span.days()) {
        status = Status::of(vec!["not every source has every day".to_string()]);
    }
    Ok(Infrastructure {
        status,
        problem_days: Some(days.iter().filter(|d| d.0 + d.1 > 0).count() as u64),
        failed_days: Some(days.iter().filter(|d| d.0 > 0).count() as u64),
        recorded_days: recorded,
    })
}

/// The recap of one period; `value` defaults to the current one. `None` for a value that
/// is malformed or not begun yet.
pub fn build(
    store: &Store,
    kind: Kind,
    value: Option<&str>,
    sources: &Sources,
    now: DateTime<Utc>,
    tz: Tz,
) -> Result<Option<Value>, rusqlite::Error> {
    let today = now.with_timezone(&tz).date_naive();
    let current = Period::containing(kind, today);
    let period = match value {
        Some(value) => Period::parse(kind, value).filter(|p| p.from <= current.from),
        None => Some(current),
    };
    let Some(period) = period else {
        return Ok(None);
    };
    let span = Span {
        from: period.from,
        through: period.to().min(today),
        current: period == current,
        today,
        tz,
    };
    let earliest = earliest(store, tz)?;
    let previous = earliest
        .filter(|first| *first < period.from)
        .map(|_| period.previous().value());

    let (weight, steps, sleep) = if sources.health {
        (
            weight(store, &span)?,
            steps(store, &span)?,
            sleep(store, &span)?,
        )
    } else {
        let off = || Status::no_data("Apple Health is turned off");
        (
            Weight {
                status: off(),
                ..Weight::default()
            },
            Steps {
                status: off(),
                ..Steps::default()
            },
            Sleep {
                status: off(),
                ..Sleep::default()
            },
        )
    };
    let finance = || Status::no_data("not available yet: there is no finance connector");

    Ok(Some(json!({
        "generated_at": now.to_rfc3339(),
        "period": kind,
        "value": period.value(),
        "from": period.from,
        "to": period.to(),
        "through": span.through,
        "so_far": span.current,
        "days": span.days(),
        "history": { "earliest": earliest },
        "previous": previous,
        "next": (!span.current).then(|| period.next().value()),
        "money": {
            "ai_spend": ai_spend(store, &span)?,
            "net_worth": finance(),
            "investment": finance(),
        },
        "health": {
            "weight": weight,
            "steps": steps,
            "sleep": sleep,
            "solar": energy(store, SOLAR, &span, &sources.solar, "no solar production stored for this period")?,
        },
        "car": {
            "charging": energy(store, CHARGED, &span, &sources.charged, "no charged energy stored for this period")?,
            "distance": distance(store, &span, &sources.odometer)?,
        },
        "activity": {
            "mail": mail(store, &span, &sources.mail)?,
            "documents": documents(store, &span)?,
            "calendar": calendar(store, &span, &sources.calendar)?,
            "news": news(store, &span, &sources.news)?,
            "infrastructure": infrastructure(store, &span, &sources.infra)?,
        },
    })))
}

#[derive(Deserialize)]
pub(crate) struct RecapQuery {
    period: Kind,
    value: Option<String>,
}

pub(crate) async fn get_recap(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<RecapQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let invalid = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "period must be month (value=YYYY-MM) or year (value=YYYY), not in the future"
            })),
        )
            .into_response()
    };
    let Ok(Query(query)) = query else {
        return invalid();
    };
    let health = state.is_enabled(APPLE_HEALTH);
    let sources = match &state.registry {
        Some(registry) => Sources::configured(registry, health),
        None => Sources {
            health,
            ..Sources::default()
        },
    };
    let built = build(
        &state.store,
        query.period,
        query.value.as_deref(),
        &sources,
        Utc::now(),
        state.tz,
    );
    match built {
        Ok(Some(body)) => Json(body).into_response(),
        Ok(None) => invalid(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("store error: {e}") })),
        )
            .into_response(),
    }
}
