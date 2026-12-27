//! From entity states to the car and solar kinds. A role without an entity stays
//! "not configured"; a role that cannot be read is "failed" with the reason, never 0.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use lios_connector_sdk::{
    CarStatus, ConnectorError, Contact, ErrorKind, Location, Reading, ReadingState, SolarStatus,
};

use super::client::{states, EntityState, HaEndpoint, StatisticsSession};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Car,
    Solar,
}

impl Section {
    pub fn as_str(self) -> &'static str {
        match self {
            Section::Car => "car",
            Section::Solar => "solar",
        }
    }
}

/// One thing an entity can be mapped to.
pub struct Role {
    pub key: &'static str,
    pub label: &'static str,
    pub section: Section,
    /// Takes a list of entities (locks, windows and doors).
    pub multiple: bool,
}

const fn car(key: &'static str, label: &'static str) -> Role {
    Role {
        key,
        label,
        section: Section::Car,
        multiple: false,
    }
}

const fn car_list(key: &'static str, label: &'static str) -> Role {
    Role {
        multiple: true,
        ..car(key, label)
    }
}

const fn solar(key: &'static str, label: &'static str) -> Role {
    Role {
        key,
        label,
        section: Section::Solar,
        multiple: false,
    }
}

pub const ROLES: [Role; 15] = [
    car("car_battery", "Battery percent"),
    car("car_range", "Range"),
    car("car_charging_state", "Charging state"),
    car("car_charging_power", "Charging power"),
    car("car_charged_energy", "Charged energy (lifetime counter)"),
    car("car_odometer", "Odometer"),
    car_list("car_locks", "Locks"),
    car_list("car_openings", "Windows and doors"),
    car("car_location", "Location"),
    solar("solar_power", "Current production"),
    solar("solar_energy_today", "Production today"),
    solar("solar_energy_total", "Lifetime production counter"),
    solar("solar_grid_power", "Grid power"),
    solar("solar_battery_percent", "Home battery percent"),
    solar("solar_battery_power", "Home battery power"),
];

pub fn role(key: &str) -> Option<&'static Role> {
    ROLES.iter().find(|r| r.key == key)
}

/// Role key -> entity ids.
pub type Mapping = BTreeMap<String, Vec<String>>;

fn has(mapping: &Mapping, section: Section) -> bool {
    mapping
        .iter()
        .any(|(key, ids)| !ids.is_empty() && role(key).is_some_and(|r| r.section == section))
}

pub fn has_car(mapping: &Mapping) -> bool {
    has(mapping, Section::Car)
}

pub fn has_solar(mapping: &Mapping) -> bool {
    has(mapping, Section::Solar)
}

/// Start of a local day, in UTC.
pub fn day_start(date: NaiveDate, tz: Tz) -> DateTime<Utc> {
    let midnight = date.and_hms_opt(0, 0, 0).expect("midnight is a valid time");
    // A skipped midnight (DST) starts an hour later.
    tz.from_local_datetime(&midnight)
        .earliest()
        .or_else(|| {
            tz.from_local_datetime(&(midnight + chrono::Duration::hours(1)))
                .earliest()
        })
        .map_or_else(|| midnight.and_utc(), |t| t.with_timezone(&Utc))
}

pub struct ReadOptions {
    pub tz: Tz,
    pub now: DateTime<Utc>,
    /// A numeric sensor not reported for longer than this is stale.
    pub sensor_stale: Duration,
}

/// What one read of an instance produces; `None` for a section with no mapped role.
pub struct Values {
    pub car: Option<CarStatus>,
    pub solar: Option<SolarStatus>,
}

struct Reader<'a> {
    states: HashMap<String, EntityState>,
    mapping: &'a Mapping,
    options: &'a ReadOptions,
}

enum Found<'a> {
    Unmapped,
    Missing(String),
    Entity(&'a str, &'a EntityState),
}

impl Reader<'_> {
    fn entity<'a>(&'a self, id: &'a str) -> Found<'a> {
        match self.states.get(id) {
            None => Found::Missing("the entity does not exist".to_string()),
            Some(s) if matches!(s.state.as_str(), "unavailable" | "unknown" | "") => {
                let state = if s.state.is_empty() {
                    "unknown"
                } else {
                    &s.state
                };
                Found::Missing(format!("the entity is {state}"))
            }
            Some(s) => Found::Entity(id, s),
        }
    }

    fn one(&self, role: &str) -> Found<'_> {
        match self.mapping.get(role).and_then(|ids| ids.first()) {
            None => Found::Unmapped,
            Some(id) => self.entity(id),
        }
    }

    /// Marks an old sensor value stale. Only sensors: a lock or a tracker that does not
    /// change need not report.
    fn age<T>(&self, mut reading: Reading<T>, id: &str) -> Reading<T> {
        let sensor = id.starts_with("sensor.") || id.starts_with("number.");
        let old = reading.updated_at.is_some_and(|at| {
            (self.options.now - at)
                .to_std()
                .is_ok_and(|age| age > self.options.sensor_stale)
        });
        if sensor && old && reading.state == ReadingState::Ok {
            reading.state = ReadingState::Stale;
            reading.reason = Some("the sensor has not reported for too long".to_string());
        }
        reading
    }

    /// A number, converted by `convert` from its unit.
    fn number(
        &self,
        role: &str,
        convert: impl Fn(f64, Option<&str>) -> Result<(f64, Option<String>), String>,
    ) -> Reading<f64> {
        let (id, entity) = match self.one(role) {
            Found::Unmapped => return Reading::default(),
            Found::Missing(reason) => return Reading::failed(reason),
            Found::Entity(id, entity) => (id, entity),
        };
        let Some(number) = entity.state.parse::<f64>().ok().filter(|n| n.is_finite()) else {
            return Reading::failed("the state is not a number");
        };
        match convert(number, entity.text("unit_of_measurement")) {
            Ok((value, unit)) => {
                self.age(Reading::ok(value, unit.as_deref(), entity.reported_at), id)
            }
            Err(reason) => Reading::failed(reason),
        }
    }

    fn contacts(&self, role: &str) -> Reading<Vec<Contact>> {
        let ids = match self.mapping.get(role) {
            Some(ids) if !ids.is_empty() => ids,
            _ => return Reading::default(),
        };
        let mut reason = None;
        let mut updated_at = None;
        let items: Vec<Contact> = ids
            .iter()
            .map(|id| {
                let (name, open) = match self.entity(id) {
                    Found::Entity(id, entity) => {
                        updated_at = updated_at.max(entity.reported_at);
                        let open = match entity.state.as_str() {
                            // binary_sensor: on is open (or, for a lock sensor, unlocked)
                            "on" | "open" | "opening" | "closing" | "unlocked" | "unlocking"
                            | "locking" | "jammed" => Some(true),
                            "off" | "closed" | "locked" => Some(false),
                            _ => {
                                reason = Some("a state could not be read".to_string());
                                None
                            }
                        };
                        (entity.text("friendly_name").unwrap_or(id).to_string(), open)
                    }
                    Found::Missing(why) => {
                        reason = Some(format!("{id}: {why}"));
                        (self.name_of(id), None)
                    }
                    Found::Unmapped => unreachable!("the id is mapped"),
                };
                Contact { name, open }
            })
            .collect();
        // One open is true whatever else is unknown; "all closed" needs all of them.
        let any_open = items.iter().any(|c| c.open == Some(true));
        let state = if reason.is_none() || any_open {
            ReadingState::Ok
        } else {
            ReadingState::Failed
        };
        Reading {
            state,
            value: Some(items),
            unit: None,
            reason,
            updated_at,
        }
    }

    fn name_of(&self, id: &str) -> String {
        self.states
            .get(id)
            .and_then(|s| s.text("friendly_name"))
            .unwrap_or(id)
            .to_string()
    }

    fn charging_state(&self) -> Reading<String> {
        match self.one("car_charging_state") {
            Found::Unmapped => Reading::default(),
            Found::Missing(reason) => Reading::failed(reason),
            Found::Entity(id, entity) => {
                let text = match entity.state.as_str() {
                    "on" if id.starts_with("binary_sensor.") => "charging".to_string(),
                    "off" if id.starts_with("binary_sensor.") => "not charging".to_string(),
                    other => other.replace('_', " ").to_lowercase(),
                };
                Reading::ok(text, None, entity.reported_at)
            }
        }
    }

    fn location(&self) -> Reading<Location> {
        match self.one("car_location") {
            Found::Unmapped => Reading::default(),
            Found::Missing(reason) => Reading::failed(reason),
            Found::Entity(_, entity) => {
                let coordinate = |key: &str, limit: f64| {
                    entity
                        .attributes
                        .get(key)
                        .and_then(serde_json::Value::as_f64)
                        .filter(|v| v.abs() <= limit)
                };
                // A geo_location entity's state is a distance, not a place.
                let name = match entity.state.as_str() {
                    "not_home" => Some("Away".to_string()),
                    "home" => Some("Home".to_string()),
                    s if s.parse::<f64>().is_ok() => {
                        entity.text("friendly_name").map(str::to_string)
                    }
                    s => Some(s.to_string()),
                };
                let location = Location {
                    name,
                    latitude: coordinate("latitude", 90.0),
                    longitude: coordinate("longitude", 180.0),
                };
                Reading::ok(location, None, entity.reported_at)
            }
        }
    }
}

fn percent(value: f64, unit: Option<&str>) -> Result<(f64, Option<String>), String> {
    match unit {
        None | Some("%") if (0.0..=100.0).contains(&value) => Ok((value, Some("%".to_string()))),
        None | Some("%") => Err("the value is not between 0 and 100".to_string()),
        Some(other) => Err(format!("the unit {other} is not a percentage")),
    }
}

fn kilowatts(value: f64, unit: Option<&str>) -> Result<(f64, Option<String>), String> {
    let factor = match unit {
        Some("W") => 0.001,
        Some("kW") => 1.0,
        Some("MW") => 1000.0,
        _ => return Err("the unit is not W, kW or MW".to_string()),
    };
    Ok((value * factor, Some("kW".to_string())))
}

/// An energy counter's value in kWh.
pub fn to_kwh(value: f64, unit: Option<&str>) -> Result<f64, String> {
    let factor = match unit {
        Some("Wh") => 0.001,
        Some("kWh") => 1.0,
        Some("MWh") => 1000.0,
        _ => return Err("the unit is not Wh, kWh or MWh".to_string()),
    };
    Ok(value * factor)
}

fn distance(value: f64, unit: Option<&str>) -> Result<(f64, Option<String>), String> {
    let unit = unit.ok_or_else(|| "the entity has no unit".to_string())?;
    if value < 0.0 {
        return Err("the value is negative".to_string());
    }
    Ok((value, Some(unit.to_string())))
}

/// Energy since local midnight from a lifetime counter: its value now less its value at
/// midnight, which only the long-term statistics know.
async fn since_midnight(
    reader: &Reader<'_>,
    role: &str,
    statistics: &mut Option<StatisticsSession>,
    endpoint: &HaEndpoint,
) -> Reading<f64> {
    let total = reader.number(role, |v, unit| {
        to_kwh(v, unit).map(|v| (v, Some("kWh".to_string())))
    });
    // An idle counter does not report, so its age says nothing here; unavailable does.
    let (Some(now_value), Some(id)) = (
        total.value,
        reader.mapping.get(role).and_then(|ids| ids.first()),
    ) else {
        return total;
    };
    let midnight = day_start(
        reader
            .options
            .now
            .with_timezone(&reader.options.tz)
            .date_naive(),
        reader.options.tz,
    );
    let baseline = async {
        if statistics.is_none() {
            *statistics = Some(StatisticsSession::open(endpoint).await?);
        }
        let session = statistics.as_mut().expect("opened above");
        let rows = session
            .statistics(id, midnight - chrono::Duration::hours(24), midnight, "hour")
            .await?;
        Ok::<_, ConnectorError>(rows.iter().rev().find_map(|r| r.state))
    }
    .await;
    match baseline {
        Ok(Some(start)) if now_value >= start => Reading::ok(
            ((now_value - start) * 1000.0).round() / 1000.0,
            Some("kWh"),
            total.updated_at,
        ),
        Ok(Some(_)) => Reading::failed("the counter was reset today"),
        Ok(None) => Reading::failed("no statistics for the start of the day"),
        Err(e) => Reading::failed(e.message),
    }
}

/// Today's production: the today counter when it is usable, else the lifetime counter.
async fn production_today(
    reader: &Reader<'_>,
    statistics: &mut Option<StatisticsSession>,
    endpoint: &HaEndpoint,
) -> Reading<f64> {
    let mut live = reader.number("solar_energy_today", |v, unit| {
        to_kwh(v, unit).map(|v| (v, Some("kWh".to_string())))
    });
    if live.state != ReadingState::NotConfigured {
        let midnight = day_start(
            reader
                .options
                .now
                .with_timezone(&reader.options.tz)
                .date_naive(),
            reader.options.tz,
        );
        // Yesterday's last value is not today's production.
        if live.value.is_some() && live.updated_at.is_some_and(|at| at < midnight) {
            live = Reading::failed("not reported yet today");
        }
    }
    if live.current().is_some() {
        return live;
    }
    let derived = since_midnight(reader, "solar_energy_total", statistics, endpoint).await;
    match (derived.state, live.state) {
        (ReadingState::Ok, _) | (_, ReadingState::NotConfigured) => derived,
        _ => live,
    }
}

/// Read every mapped role of one instance. Fails only when the instance cannot be read
/// at all.
pub async fn read(
    http: &reqwest::Client,
    endpoint: &HaEndpoint,
    mapping: &Mapping,
    options: &ReadOptions,
) -> Result<Values, ConnectorError> {
    let reader = Reader {
        states: states(http, endpoint).await?,
        mapping,
        options,
    };
    if reader.states.is_empty() {
        return Err(ConnectorError::new(
            ErrorKind::Parse,
            None,
            "states: Home Assistant returned no entities",
        ));
    }
    let mut statistics = None;
    let car = if has_car(mapping) {
        Some(CarStatus {
            battery_percent: reader.number("car_battery", percent),
            range: reader.number("car_range", distance),
            charging_state: reader.charging_state(),
            charging_power_kw: reader.number("car_charging_power", kilowatts),
            odometer: reader.number("car_odometer", distance),
            charged_today_kwh: since_midnight(
                &reader,
                "car_charged_energy",
                &mut statistics,
                endpoint,
            )
            .await,
            locks: reader.contacts("car_locks"),
            openings: reader.contacts("car_openings"),
            location: reader.location(),
        })
    } else {
        None
    };
    let solar = if has_solar(mapping) {
        Some(SolarStatus {
            power_kw: reader.number("solar_power", kilowatts),
            today_kwh: production_today(&reader, &mut statistics, endpoint).await,
            grid_power_kw: reader.number("solar_grid_power", kilowatts),
            battery_percent: reader.number("solar_battery_percent", percent),
            battery_power_kw: reader.number("solar_battery_power", kilowatts),
        })
    } else {
        None
    };
    if let Some(session) = statistics {
        session.close().await;
    }
    Ok(Values { car, solar })
}
