//! The recap against invented history.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use http_body_util::BodyExt;
use lios_connector_sdk::ProviderValues;
use lios_connectors::{ClaudeCli, ClaudeConnector, CodexAuthStore, CodexEndpoints};
use lios_server::api::{router, AppState};
use lios_server::connectors::{ConnectorDefaults, Registry};
use lios_server::recap::{build, Kind, Period, Sources};
use lios_server::store::{NewHealthMeasurement, Store};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";
const TZ: Tz = chrono_tz::Europe::Vienna;
/// Words that must never appear in a recap.
const SECRET: &str = "PRIVATE-CONTENT";

/// A store on disk, with a second connection to put rows in directly.
struct Fixture {
    store: Arc<Store>,
    db: Connection,
    path: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn fixture(tag: &str) -> Fixture {
    let path = std::env::temp_dir().join(format!(
        "lios-recap-{tag}-{}-{}.db",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let store = Arc::new(Store::open(&path).unwrap());
    let db = Connection::open(&path).unwrap();
    Fixture { store, db, path }
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

impl Fixture {
    fn total_usage(&self, time: &str, total: f64) {
        let values = ProviderValues {
            total_usage: Some(total),
            ..Default::default()
        };
        self.store
            .record("openrouter", at(time), "ok", None, Some(&values))
            .unwrap();
    }

    fn health(&self, metric: &str, time: &str, value: f64) {
        let item = NewHealthMeasurement {
            client_id: format!("{metric}-{time}"),
            metric: metric.to_string(),
            value,
            unit: String::new(),
            measured_at: at(time),
        };
        self.store
            .upsert_health_measurements("health", &[item])
            .unwrap();
    }

    fn daily(&self, source: &str, metric: &str, date: &str, value: f64, unit: &str) {
        self.store
            .put_daily_value(source, metric, date.parse().unwrap(), value, unit, "live")
            .unwrap();
    }

    fn mail(&self, id: &str, first_seen: &str, bucket: Option<&str>) {
        self.db
            .execute(
                "INSERT INTO mail_items (account, email_id, subject, sender_name,
                     sender_address, received_at, fetched_at, snippet, bucket)
                 VALUES ('a', ?1, ?2, ?2, ?2, 0, ?3, ?2, ?4)",
                params![id, SECRET, at(first_seen).timestamp_millis(), bucket],
            )
            .unwrap();
    }

    fn run(&self, sql: &str) {
        self.db.execute_batch(sql).unwrap();
    }

    fn recap(&self, kind: Kind, value: &str, now: &str) -> Value {
        self.recap_of(&health_only(), kind, value, now)
    }

    fn recap_of(&self, sources: &Sources, kind: Kind, value: &str, now: &str) -> Value {
        build(&self.store, kind, Some(value), sources, at(now), TZ)
            .unwrap()
            .unwrap()
    }
}

/// Apple Health on, nothing else set up.
fn health_only() -> Sources {
    Sources {
        health: true,
        ..Sources::default()
    }
}

/// Every item of a recap, by `section.item`.
fn items(recap: &Value) -> Vec<(String, &Value)> {
    ["money", "health", "car", "activity"]
        .iter()
        .flat_map(|section| {
            recap[section]
                .as_object()
                .unwrap()
                .iter()
                .map(move |(name, item)| (format!("{section}.{name}"), item))
        })
        .collect()
}

/// An item without data carries a reason and no number.
fn assert_no_data(name: &str, item: &Value) {
    assert_eq!(item["state"], "no_data", "{name}: {item}");
    assert!(item["reason"].is_string(), "{name}");
    for (key, value) in item.as_object().unwrap() {
        let empty = match value {
            // Only the counts of recorded days may say zero.
            Value::Number(n) => {
                ["days", "nights", "recorded_days"].contains(&key.as_str()) && n.as_u64() == Some(0)
            }
            Value::Array(list) => list.is_empty(),
            Value::Bool(flag) => !flag,
            _ => true,
        };
        assert!(empty, "{name}.{key} is {value} without data");
    }
}

#[test]
fn reads_periods() {
    let month = Period::parse(Kind::Month, "2028-02").unwrap();
    assert_eq!(month.to().to_string(), "2028-02-29");
    assert_eq!(month.value(), "2028-02");
    let year = Period::parse(Kind::Year, "2026").unwrap();
    assert_eq!(year.to().to_string(), "2026-12-31");
    for bad in ["2026-13", "2026-1", "26-01", "2026", "2026-01-01", ""] {
        assert!(Period::parse(Kind::Month, bad).is_none(), "{bad}");
    }
    for bad in ["2026-01", "+026", "20260"] {
        assert!(Period::parse(Kind::Year, bad).is_none(), "{bad}");
    }
}

#[test]
fn nothing_stored_is_no_data_everywhere() {
    let f = fixture("empty");
    for (kind, value) in [(Kind::Month, "2026-12"), (Kind::Year, "2026")] {
        let recap = f.recap(kind, value, "2026-12-28T12:00:00Z");
        for (name, item) in items(&recap) {
            assert_no_data(&name, item);
        }
        assert_eq!(recap["history"]["earliest"], Value::Null);
        assert_eq!(recap["previous"], Value::Null);
        assert_eq!(recap["next"], Value::Null);
    }
}

#[test]
fn a_missing_table_is_no_data() {
    let f = fixture("missing");
    for table in [
        "snapshots",
        "health_measurements",
        "daily_values",
        "mail_items",
        "mail_sync",
        "documents",
        "documents_daily",
        "documents_sync",
        "calendar_daily",
        "news_items",
        "news_feeds",
        "infra_daily",
    ] {
        f.run(&format!("DROP TABLE {table}"));
    }
    let recap = f.recap(Kind::Year, "2026", "2026-12-28T12:00:00Z");
    for (name, item) in items(&recap) {
        assert_no_data(&name, item);
    }
}

#[test]
fn a_period_before_any_data() {
    let f = fixture("before");
    f.daily("ha:home", "solar_kwh", "2026-11-10", 3.0, "kWh");
    f.total_usage("2026-11-01T10:00:00Z", 5.0);
    f.total_usage("2026-11-02T10:00:00Z", 6.0);
    let recap = f.recap(Kind::Month, "2026-09", "2026-12-28T12:00:00Z");
    for (name, item) in items(&recap) {
        assert_no_data(&name, item);
    }
    assert_eq!(recap["history"]["earliest"], "2026-11-01");
    assert_eq!(recap["previous"], Value::Null);
    assert_eq!(recap["next"], "2026-10");
    // The first month with data has nothing before it.
    let first = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    assert_eq!(first["previous"], Value::Null);
    let later = f.recap(Kind::Month, "2026-12", "2026-12-28T12:00:00Z");
    assert_eq!(later["previous"], "2026-11");
}

#[test]
fn sums_a_month_and_a_year() {
    let f = fixture("sums");
    for day in 1..=30 {
        let date = format!("2026-11-{day:02}");
        f.daily("ha:home", "solar_kwh", &date, 2.0, "kWh");
        f.daily("ha:home", "charged_kwh", &date, 0.0, "kWh");
    }
    f.daily("ha:home", "solar_kwh", "2026-10-31", 100.0, "kWh");
    f.daily("ha:home", "odometer", "2026-10-31", 1000.0, "km");
    f.daily("ha:home", "odometer", "2026-11-15", 1200.0, "km");
    f.daily("ha:home", "odometer", "2026-11-30", 1500.0, "km");

    let month = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    let solar = &month["health"]["solar"];
    assert_eq!(solar["state"], "ok", "{solar}");
    assert_eq!(solar["total_kwh"], 60.0);
    // Recorded zeros are real zeros.
    assert_eq!(month["car"]["charging"]["total_kwh"], 0.0);
    assert_eq!(month["car"]["charging"]["state"], "ok");
    assert_eq!(month["car"]["distance"]["state"], "ok");
    assert_eq!(month["car"]["distance"]["value"], 500.0);
    assert_eq!(month["car"]["distance"]["unit"], "km");

    let year = f.recap(Kind::Year, "2026", "2026-12-28T12:00:00Z");
    assert_eq!(year["health"]["solar"]["total_kwh"], 160.0);
    assert_eq!(year["health"]["solar"]["state"], "partial");
    assert_eq!(year["car"]["distance"]["value"], 500.0);
    assert_eq!(year["car"]["distance"]["state"], "partial");
}

#[test]
fn a_second_source_with_gaps_makes_the_sum_partial() {
    let f = fixture("sources");
    for day in 1..=30 {
        f.daily(
            "ha:a",
            "solar_kwh",
            &format!("2026-11-{day:02}"),
            1.0,
            "kWh",
        );
    }
    f.daily("ha:b", "solar_kwh", "2026-11-01", 1.0, "kWh");
    let recap = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    assert_eq!(recap["health"]["solar"]["state"], "partial");
    assert_eq!(recap["health"]["solar"]["total_kwh"], 31.0);
}

#[test]
fn the_current_period_runs_through_today() {
    let f = fixture("current");
    for day in 1..=28 {
        f.daily(
            "ha:home",
            "solar_kwh",
            &format!("2026-12-{day:02}"),
            1.0,
            "kWh",
        );
    }
    // A day that has not come yet counts for nothing.
    f.daily("ha:home", "solar_kwh", "2026-12-30", 50.0, "kWh");
    let recap = f.recap(Kind::Month, "2026-12", "2026-12-28T12:00:00Z");
    assert_eq!(recap["so_far"], true);
    assert_eq!(recap["through"], "2026-12-28");
    assert_eq!(recap["to"], "2026-12-31");
    assert_eq!(recap["days"], 28);
    assert_eq!(recap["health"]["solar"]["state"], "ok");
    assert_eq!(recap["health"]["solar"]["total_kwh"], 28.0);

    let now = at("2026-12-28T12:00:00Z");
    for (kind, future) in [(Kind::Month, "2027-01"), (Kind::Year, "2027")] {
        assert!(build(&f.store, kind, Some(future), &health_only(), now, TZ)
            .unwrap()
            .is_none());
    }
    // Without a value, the current period.
    let default = build(&f.store, Kind::Year, None, &health_only(), now, TZ)
        .unwrap()
        .unwrap();
    assert_eq!(default["value"], "2026");
}

#[test]
fn days_months_and_years_are_local() {
    let f = fixture("tz");
    // 23:30 UTC on 31 December is 00:30 on 1 January in Vienna.
    f.mail("old", "2025-12-31T22:30:00Z", Some("fyi"));
    f.mail("new", "2025-12-31T23:30:00Z", Some("important"));
    f.health("weight", "2025-12-31T23:30:00Z", 80.0);
    f.health("steps", "2025-12-31T23:30:00Z", 100.0);
    // Summer time: 22:30 UTC on 30 June is 00:30 on 1 July.
    f.mail("july", "2026-06-30T22:30:00Z", None);
    let now = "2026-12-28T12:00:00Z";

    let december = f.recap(Kind::Month, "2025-12", now);
    assert_eq!(december["activity"]["mail"]["total"], 1);
    assert_eq!(december["activity"]["mail"]["fyi"], 1);
    assert_no_data("weight", &december["health"]["weight"]);
    assert_no_data("steps", &december["health"]["steps"]);

    let january = f.recap(Kind::Month, "2026-01", now);
    assert_eq!(january["activity"]["mail"]["important"], 1);
    assert_eq!(january["health"]["weight"]["start"]["date"], "2026-01-01");
    assert_eq!(january["health"]["steps"]["total"], 100);

    assert_eq!(
        f.recap(Kind::Year, "2025", now)["activity"]["mail"]["total"],
        1
    );
    assert_eq!(
        f.recap(Kind::Year, "2026", now)["activity"]["mail"]["total"],
        2
    );
    let june = f.recap(Kind::Month, "2026-06", now);
    assert_no_data("mail", &june["activity"]["mail"]);
    let july = f.recap(Kind::Month, "2026-07", now);
    assert_eq!(july["activity"]["mail"]["unclassified"], 1);

    // The new year begins at local midnight.
    let turn = build(
        &f.store,
        Kind::Year,
        None,
        &health_only(),
        at("2026-12-31T23:30:00Z"),
        TZ,
    )
    .unwrap()
    .unwrap();
    assert_eq!(turn["value"], "2027");
}

#[test]
fn ai_spend_is_the_difference_of_the_total() {
    let f = fixture("spend");
    f.total_usage("2026-10-31T22:55:00Z", 10.0); // 23:55 local, before November
    f.total_usage("2026-11-15T10:00:00Z", 13.0);
    f.total_usage("2026-11-30T22:50:00Z", 17.5);
    f.total_usage("2026-12-01T10:00:00Z", 18.0);
    f.total_usage("2026-12-28T11:00:00Z", 20.0);
    let now = "2026-12-28T12:00:00Z";

    let november = f.recap(Kind::Month, "2026-11", now)["money"]["ai_spend"].clone();
    assert_eq!(november["state"], "ok", "{november}");
    assert_eq!(november["amount"], 7.5);
    assert_eq!(november["approximate"], true);
    assert_eq!(november["baseline_at"], "2026-10-31T22:55:00Z");

    let december = f.recap(Kind::Month, "2026-12", now)["money"]["ai_spend"].clone();
    assert_eq!(december["state"], "ok", "{december}");
    assert_eq!(december["amount"], 2.5);

    // The year began before the first reading.
    let year = f.recap(Kind::Year, "2026", now)["money"]["ai_spend"].clone();
    assert_eq!(year["state"], "partial");
    assert_eq!(year["amount"], 10.0);
    assert_eq!(year["approximate"], true);

    // Readings that stop early leave a finished month partial.
    let later = f.recap(Kind::Month, "2026-12", "2027-02-01T12:00:00Z");
    assert_eq!(later["money"]["ai_spend"]["state"], "partial");
    let january = f.recap(Kind::Month, "2027-01", "2027-02-01T12:00:00Z");
    assert_no_data("spend", &january["money"]["ai_spend"]);
}

#[test]
fn a_single_reading_is_not_a_spend_or_a_distance() {
    let f = fixture("single");
    f.total_usage("2026-11-15T10:00:00Z", 13.0);
    f.daily("ha:home", "odometer", "2026-11-15", 1200.0, "km");
    f.health("weight", "2026-11-15T10:00:00Z", 80.0);
    let recap = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    assert_no_data("spend", &recap["money"]["ai_spend"]);
    assert_no_data("distance", &recap["car"]["distance"]);
    let weight = &recap["health"]["weight"];
    assert_eq!(weight["state"], "partial");
    assert_eq!(weight["delta"], Value::Null);
}

#[test]
fn weight_steps_and_sleep() {
    let f = fixture("health");
    f.health("weight", "2026-11-02T06:00:00Z", 82.0);
    f.health("weight", "2026-11-02T07:00:00Z", 81.8);
    f.health("weight", "2026-11-28T06:00:00Z", 80.3);
    f.health("steps", "2026-11-02T08:00:00Z", 1000.0);
    f.health("steps", "2026-11-02T09:00:00Z", 500.0);
    f.health("steps", "2026-11-03T09:00:00Z", 2500.0);
    // Two nights, the first begun in October.
    f.health("sleep_core", "2026-10-31T22:00:00Z", 420.0);
    f.health("sleep_core", "2026-11-02T22:00:00Z", 360.0);
    let recap = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    let health = &recap["health"];
    assert_eq!(health["weight"]["state"], "ok");
    assert_eq!(health["weight"]["start"]["value"], 81.8);
    assert_eq!(health["weight"]["end"]["value"], 80.3);
    assert_eq!(health["weight"]["delta"], -1.5);
    assert_eq!(health["weight"]["series"].as_array().unwrap().len(), 2);
    assert_eq!(health["steps"]["total"], 4000);
    assert_eq!(health["steps"]["average"], 2000);
    assert_eq!(health["steps"]["days"], 2);
    assert_eq!(health["steps"]["state"], "partial");
    assert_eq!(health["sleep"]["nights"], 2);
    assert_eq!(health["sleep"]["average_minutes"], 390);

    let off = build(
        &f.store,
        Kind::Month,
        Some("2026-11"),
        &Sources::default(),
        at("2026-12-28T12:00:00Z"),
        TZ,
    )
    .unwrap()
    .unwrap();
    for name in ["weight", "steps", "sleep"] {
        assert_no_data(name, &off["health"][name]);
    }
}

#[test]
fn counts_activity() {
    let f = fixture("activity");
    f.mail("1", "2026-11-02T10:00:00Z", Some("important"));
    f.mail("2", "2026-11-03T10:00:00Z", Some("action_needed"));
    f.mail("3", "2026-11-04T10:00:00Z", Some("newsletter"));
    f.run(&format!(
        "INSERT INTO documents_daily (date, new, needs_action) VALUES ('2026-11-05', 3, 1);
         INSERT INTO documents (id, title, tags, added_at, first_seen_at)
             VALUES (1, '{SECRET}', '[]', 0, {});
         INSERT INTO calendar_daily VALUES ('iphone', '2026-11-05', 2),
             ('caldav', '2026-11-05', 2), ('iphone', '2026-11-06', 0);
         INSERT INTO news_items (feed, title, url, source, snippet, first_seen_at)
             VALUES ('f', '{SECRET}', '{SECRET}', '{SECRET}', '{SECRET}', {0});
         INSERT INTO infra_daily VALUES ('pbs', '2026-11-05', 1, 0),
             ('k3s', '2026-11-05', 0, 2), ('pbs', '2026-11-06', 0, 0);",
        at("2026-11-05T10:00:00Z").timestamp_millis()
    ));
    let recap = f.recap(Kind::Month, "2026-11", "2026-12-28T12:00:00Z");
    let activity = &recap["activity"];
    assert_eq!(activity["mail"]["total"], 3);
    assert_eq!(activity["mail"]["action_needed"], 1);
    assert_eq!(activity["mail"]["fyi"], 0);
    assert_eq!(activity["documents"]["new"], 3);
    assert_eq!(activity["documents"]["needs_action"], 1);
    // One document was never checked.
    assert_eq!(activity["documents"]["state"], "partial");
    let reason = activity["documents"]["reason"].as_str().unwrap();
    assert!(reason.contains("1 not checked for action"), "{reason}");
    assert_eq!(
        activity["calendar"]["sources"],
        json!([
            { "source": "caldav", "events": 2, "days": 1 },
            { "source": "iphone", "events": 2, "days": 2 },
        ])
    );
    assert_eq!(activity["news"]["new"], 1);
    assert_eq!(activity["infrastructure"]["problem_days"], 1);
    assert_eq!(activity["infrastructure"]["failed_days"], 1);
    assert_eq!(activity["infrastructure"]["recorded_days"], 2);
    assert!(!recap.to_string().contains(SECRET), "{recap}");
}

#[test]
fn a_source_that_stopped_is_not_hidden_by_one_that_answers() {
    let f = fixture("silent");
    let now = "2026-12-28T12:00:00Z";
    let both = |a: &str, b: &str| vec![a.to_string(), b.to_string()];
    let sources = Sources {
        health: true,
        mail: both("a", "b"),
        news: both("one", "two"),
        solar: both("ha:a", "ha:b"),
        odometer: both("ha:a", "ha:b"),
        calendar: both("calendar_iphone", "calendar_caldav"),
        infra: both("k3s", "pbs"),
        ..Sources::default()
    };
    f.mail("1", "2026-10-01T10:00:00Z", Some("fyi"));
    f.mail("2", "2026-11-01T10:00:00Z", Some("fyi"));
    let read = |day: &str| at(&format!("{day}T11:00:00Z")).timestamp_millis();
    let (now_read, old_read) = (read("2026-12-28"), read("2026-11-03"));
    f.run(&format!(
        "INSERT INTO mail_sync (account, last_success_at)
             VALUES ('a', {now_read}), ('b', {old_read});
         INSERT INTO news_feeds (url, last_success_at)
             VALUES ('one', {now_read}), ('two', {old_read});
         INSERT INTO news_items (feed, title, url, source, snippet, first_seen_at)
             VALUES ('one', 't', 'u', 's', '', {});",
        read("2026-11-02")
    ));
    for source in ["ha:a", "ha:b"] {
        f.daily(source, "solar_kwh", "2026-10-31", 1.0, "kWh");
        f.daily(source, "odometer", "2026-10-31", 1000.0, "km");
    }
    for source in ["calendar_iphone", "calendar_caldav"] {
        f.run(&format!(
            "INSERT INTO calendar_daily VALUES ('{source}', '2026-10-31', 1)"
        ));
    }
    for source in ["k3s", "pbs"] {
        f.run(&format!(
            "INSERT INTO infra_daily VALUES ('{source}', '2026-10-31', 0, 0)"
        ));
    }
    // In November only one of each is recorded, on every day.
    for day in 1..=30 {
        let date = format!("2026-11-{day:02}");
        f.daily("ha:a", "solar_kwh", &date, 1.0, "kWh");
        f.daily("ha:a", "odometer", &date, 1000.0 + f64::from(day), "km");
        f.run(&format!(
            "INSERT INTO calendar_daily VALUES ('calendar_iphone', '{date}', 1);
             INSERT INTO infra_daily VALUES ('k3s', '{date}', 0, 0)"
        ));
    }
    let recap = f.recap_of(&sources, Kind::Month, "2026-11", now);
    for (section, item) in [
        ("health", "solar"),
        ("car", "distance"),
        ("activity", "mail"),
        ("activity", "news"),
        ("activity", "calendar"),
        ("activity", "infrastructure"),
    ] {
        let found = &recap[section][item];
        assert_eq!(found["state"], "partial", "{item}: {found}");
    }
    // A source that is switched off no longer counts.
    let one = Sources {
        health: true,
        mail: vec!["a".to_string()],
        news: vec!["one".to_string()],
        solar: vec!["ha:a".to_string()],
        odometer: vec!["ha:a".to_string()],
        calendar: vec!["calendar_iphone".to_string()],
        infra: vec!["k3s".to_string()],
        ..Sources::default()
    };
    let recap = f.recap_of(&one, Kind::Month, "2026-11", now);
    for (section, item) in [
        ("health", "solar"),
        ("car", "distance"),
        ("activity", "mail"),
        ("activity", "calendar"),
        ("activity", "infrastructure"),
    ] {
        let found = &recap[section][item];
        assert_eq!(found["state"], "ok", "{item}: {found}");
    }
}

#[test]
fn a_night_is_not_cut_at_the_end_of_a_period() {
    let f = fixture("night");
    // 22:00 to 23:30, awake over midnight, 00:15 to 05:15 local: the night of 1 December.
    f.health("sleep_core", "2026-11-30T21:00:00Z", 90.0);
    f.health("sleep_core", "2026-11-30T23:15:00Z", 300.0);
    let now = "2026-12-28T12:00:00Z";
    let november = f.recap(Kind::Month, "2026-11", now);
    assert_no_data("sleep", &november["health"]["sleep"]);
    let december = f.recap(Kind::Month, "2026-12", now);
    assert_eq!(december["health"]["sleep"]["average_minutes"], 390);
}

async fn get(f: &Fixture, uri: &str, token: Option<&str>) -> (StatusCode, String) {
    let state = AppState::new(
        f.store.clone(),
        TOKEN.to_string(),
        Duration::from_secs(1800),
        TZ,
    );
    let mut request = Request::builder().uri(uri);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = router(state)
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn the_api_needs_the_token_and_a_valid_period() {
    let f = fixture("api");
    f.mail("1", "2026-01-02T10:00:00Z", Some("fyi"));
    let uri = "/v1/recap?period=year&value=2026";
    for token in [None, Some("wrong-token-0123456789")] {
        assert_eq!(get(&f, uri, token).await.0, StatusCode::UNAUTHORIZED);
    }
    // Not even the shape of the query is told without the token.
    assert_eq!(
        get(&f, "/v1/recap?period=week", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = get(&f, uri, Some(TOKEN)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(SECRET));
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["activity"]["mail"]["total"], 1);
    assert_eq!(
        get(&f, "/v1/recap?period=month", Some(TOKEN)).await.0,
        StatusCode::OK
    );
    for bad in [
        "/v1/recap",
        "/v1/recap?period=week",
        "/v1/recap?period=month&value=2026",
        "/v1/recap?period=year&value=9999",
    ] {
        assert_eq!(
            get(&f, bad, Some(TOKEN)).await.0,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
}

/// Which sources count comes from the connector settings.
#[tokio::test]
async fn the_api_judges_by_the_accounts_that_are_on() {
    let f = fixture("registry");
    f.mail("1", "2026-01-02T10:00:00Z", Some("fyi"));
    f.run(&format!(
        "INSERT INTO mail_sync (account, last_success_at) VALUES ('a', {});",
        Utc::now().timestamp_millis()
    ));
    let dir = f.path.with_extension("d");
    std::fs::create_dir_all(&dir).unwrap();
    let defaults = ConnectorDefaults {
        openrouter_api_key: None,
        openrouter_management_key: None,
        openrouter_base_url: None,
        litellm_base_url: None,
        litellm_api_key: None,
        claude: ClaudeConnector::new(ClaudeCli::new(dir.join("claude"), dir.join("config"))),
        codex_store: CodexAuthStore::new(dir.join("codex-auth.json")),
        codex_endpoints: CodexEndpoints::default(),
        mail_url: Some("http://127.0.0.1:9".to_string()),
        mail_token: None,
        mail_accounts: vec!["a".to_string(), "b".to_string()],
        ai_base_url: None,
        ai_key: None,
        ai_model: None,
        ha_instances: Vec::new(),
        caldav_url: None,
        caldav_username: None,
        caldav_password: None,
        news_prompt: None,
        news_feeds: Vec::new(),
        paperless_url: None,
        paperless_token: None,
        paperless_web_url: None,
        documents_prompt: None,
        infra: Default::default(),
    };
    let registry = Arc::new(Registry::load(dir.join("settings.json"), defaults).unwrap());
    let app = router(
        AppState::new(
            f.store.clone(),
            TOKEN.to_string(),
            Duration::from_secs(1800),
            TZ,
        )
        .with_registry(registry),
    );
    let call = |method: &str, uri: &str, body: &str| {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };
    let uri = "/v1/recap?period=year&value=2026";
    let mail = call("GET", uri, "").await["activity"]["mail"].clone();
    let reason = mail["reason"].as_str().unwrap();
    assert!(reason.contains("never read"), "{mail}");

    call("PUT", "/v1/connectors/mail", r#"{"accounts":{"b":false}}"#).await;
    let mail = call("GET", uri, "").await["activity"]["mail"].clone();
    assert!(!mail.to_string().contains("never read"), "{mail}");
    let _ = std::fs::remove_dir_all(dir);
}
