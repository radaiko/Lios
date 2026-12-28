//! Calendar events as every calendar source delivers them, and reading them out of
//! iCalendar (RFC 5545) text with recurrences written out.
//!
//! Errors never quote calendar content.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use rrule::{RRule, Unvalidated};

const TITLE_CHARS: usize = 300;
/// Most occurrences one series contributes to a window.
const MAX_OCCURRENCES: u16 = 500;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum When {
    /// `end` is exclusive.
    Timed {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    },
    /// Whole days, without a timezone; `end` is exclusive.
    AllDay { start: NaiveDate, end: NaiveDate },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEvent {
    pub title: String,
    pub location: Option<String>,
    pub calendar: String,
    pub when: When,
}

/// The time range a source is asked for.
#[derive(Debug, Clone, Copy)]
pub struct Window {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

impl Window {
    pub fn overlaps(&self, when: &When) -> bool {
        match when {
            When::Timed { start, end } => {
                *start < self.to && (*end > self.from || *start >= self.from)
            }
            // Whole days are kept a day wider: where they lie depends on the reader.
            When::AllDay { start, end } => {
                *start <= self.to.date_naive() && *end >= self.from.date_naive()
            }
        }
    }
}

pub fn clip(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").chars().take(TITLE_CHARS).collect()
}

struct Property {
    name: String,
    params: HashMap<String, String>,
    value: String,
}

/// `NAME;PARAM=value:VALUE`. A quoted parameter may hold ':' and ';'.
fn property(line: &str) -> Option<Property> {
    let mut quoted = false;
    let mut parts = Vec::new();
    let mut last = 0;
    let mut value = None;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&line[last..i]);
                last = i + 1;
            }
            ':' if !quoted => {
                parts.push(&line[last..i]);
                value = Some(&line[i + 1..]);
                break;
            }
            _ => {}
        }
    }
    let mut parts = parts.into_iter();
    let name = parts.next()?.to_ascii_uppercase();
    let params = parts
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_ascii_uppercase(), v.trim_matches('"').to_string()))
        .collect();
    Some(Property {
        name,
        params,
        value: value?.to_string(),
    })
}

/// The properties of each VEVENT. Alarms and other parts inside one are skipped.
fn events(text: &str) -> Vec<Vec<Property>> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        // A line starting with a space continues the one before.
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(rest), Some(last)) => last.push_str(rest),
            _ => lines.push(line.to_string()),
        }
    }
    let mut events = Vec::new();
    let mut current: Option<Vec<Property>> = None;
    let mut nested = 0;
    for line in lines {
        let upper = line.trim_end().to_ascii_uppercase();
        if upper == "BEGIN:VEVENT" {
            current = Some(Vec::new());
            nested = 0;
        } else if upper == "END:VEVENT" {
            events.extend(current.take());
        } else if upper.starts_with("BEGIN:") {
            nested += 1;
        } else if upper.starts_with("END:") {
            nested -= 1;
        } else if let (Some(event), 0) = (current.as_mut(), nested) {
            event.extend(property(&line));
        }
    }
    events
}

fn unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n' | 'N') => out.push(' '),
                Some(other) => out.push(other),
                None => {}
            },
            c => out.push(c),
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Moment {
    Date(NaiveDate),
    Time(DateTime<Tz>),
}

/// A date or date-time value. A time without a zone, or in one that is not an IANA name,
/// is read in `local`.
fn moment(value: &str, zone: Option<&String>, local: Tz) -> Option<Moment> {
    let value = value.trim();
    if value.len() == 8 {
        return NaiveDate::parse_from_str(value, "%Y%m%d")
            .ok()
            .map(Moment::Date);
    }
    let (value, tz) = match value.strip_suffix('Z') {
        Some(utc) => (utc, Tz::UTC),
        None => (
            value,
            zone.and_then(|z| z.trim_start_matches('/').parse().ok())
                .unwrap_or(local),
        ),
    };
    let naive = NaiveDateTime::parse_from_str(value, "%Y%m%dT%H%M%S").ok()?;
    at(tz, naive).map(Moment::Time)
}

/// The clock time in `tz`; one skipped by a DST change moves an hour on.
fn at(tz: Tz, naive: NaiveDateTime) -> Option<DateTime<Tz>> {
    tz.from_local_datetime(&naive).earliest().or_else(|| {
        tz.from_local_datetime(&(naive + Duration::hours(1)))
            .earliest()
    })
}

/// `P1DT2H30M` and `P2W`.
fn duration(value: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut number = String::new();
    for c in value.trim().trim_start_matches(['+', 'P']).chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        if c == 'T' {
            continue;
        }
        let n: i64 = std::mem::take(&mut number).parse().ok()?;
        if n > 100_000 {
            return None;
        }
        total += match c {
            'W' => Duration::weeks(n),
            'D' => Duration::days(n),
            'H' => Duration::hours(n),
            'M' => Duration::minutes(n),
            'S' => Duration::seconds(n),
            _ => return None,
        };
    }
    Some(total)
}

struct Component {
    uid: String,
    title: String,
    location: Option<String>,
    start: Moment,
    /// Days for whole-day events.
    length: Duration,
    rule: Option<String>,
    extra: Vec<Moment>,
    excluded: Vec<Moment>,
    /// The occurrence of a series this one replaces.
    replaces: Option<Moment>,
    /// The replacement holds for the later occurrences too.
    onwards: bool,
    cancelled: bool,
}

fn component(properties: &[Property], local: Tz) -> Option<Component> {
    let find = |name: &str| properties.iter().find(|p| p.name == name);
    let read = |p: &Property| moment(&p.value, p.params.get("TZID"), local);
    let list = |name: &str| -> Vec<Moment> {
        properties
            .iter()
            .filter(|p| p.name == name)
            .flat_map(|p| {
                p.value
                    .split(',')
                    .filter_map(|v| moment(v, p.params.get("TZID"), local))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let start = read(find("DTSTART")?)?;
    let length = match (start, find("DTEND").and_then(read)) {
        (Moment::Date(start), Some(Moment::Date(end))) => end - start,
        (Moment::Time(start), Some(Moment::Time(end))) => end - start,
        _ => find("DURATION")
            .and_then(|p| duration(&p.value))
            .unwrap_or_else(|| match start {
                Moment::Date(_) => Duration::days(1),
                Moment::Time(_) => Duration::zero(),
            }),
    };
    let length = match start {
        Moment::Date(_) => length.max(Duration::days(1)),
        Moment::Time(_) => length.max(Duration::zero()),
    };
    let text = |name: &str| {
        find(name)
            .map(|p| clip(&unescape(&p.value)))
            .filter(|t| !t.is_empty())
    };
    Some(Component {
        uid: find("UID").map(|p| p.value.clone()).unwrap_or_default(),
        title: text("SUMMARY").unwrap_or_else(|| "(no title)".to_string()),
        location: text("LOCATION"),
        start,
        length,
        rule: find("RRULE").map(|p| p.value.clone()),
        extra: list("RDATE"),
        excluded: list("EXDATE"),
        replaces: find("RECURRENCE-ID").and_then(read),
        onwards: find("RECURRENCE-ID")
            .and_then(|p| p.params.get("RANGE"))
            .is_some_and(|r| r.eq_ignore_ascii_case("THISANDFUTURE")),
        cancelled: find("STATUS").is_some_and(|p| p.value.eq_ignore_ascii_case("CANCELLED")),
    })
}

/// Identifies an occurrence of a series.
fn key(moment: &Moment) -> i64 {
    match moment {
        Moment::Date(date) => date.and_time(Default::default()).and_utc().timestamp(),
        Moment::Time(time) => time.timestamp(),
    }
}

/// Rules that repeat many times a day. Events do not, and writing one out from its first
/// occurrence could take for ever.
fn too_frequent(rule: &str) -> bool {
    rule.to_ascii_uppercase().split(';').any(|part| {
        matches!(part.split_once('='), Some(("FREQ", "SECONDLY" | "MINUTELY" | "HOURLY")))
            || matches!(part.split_once('='), Some(("BYSECOND" | "BYMINUTE" | "BYHOUR", list)) if list.contains(','))
    })
}

/// The starts of a series within the window. `None` when the rule cannot be read or
/// yields more than a series may.
fn starts(component: &Component, rule: &str, window: Window) -> Option<Vec<Moment>> {
    if too_frequent(rule) {
        return None;
    }
    let tz = match component.start {
        Moment::Date(_) => Tz::UTC,
        Moment::Time(time) => time.timezone(),
    };
    let start = match component.start {
        Moment::Date(date) => at(Tz::UTC, date.and_time(Default::default()))?,
        Moment::Time(time) => time,
    };
    // The rule's UNTIL must be in UTC; files give dates and local times too.
    let rule = rule
        .split(';')
        .map(|part| match part.split_once('=') {
            Some((name, value)) if name.eq_ignore_ascii_case("UNTIL") => {
                let value = value.trim();
                let until = match value.len() {
                    8 => format!("{value}T235959Z"),
                    _ if value.ends_with('Z') => value.to_string(),
                    _ => match moment(value, None, tz) {
                        Some(Moment::Time(t)) => {
                            t.with_timezone(&Utc).format("%Y%m%dT%H%M%SZ").to_string()
                        }
                        _ => value.to_string(),
                    },
                };
                format!("UNTIL={until}")
            }
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join(";");
    let rule: RRule<Unvalidated> = rule.parse().ok()?;
    let zone = rrule::Tz::Tz(tz);
    let set = rule.build(start.with_timezone(&zone)).ok()?;
    let from = (window.from - component.length - Duration::days(1)).with_timezone(&zone);
    let to = (window.to + Duration::days(1)).with_timezone(&zone);
    let found = set.after(from).before(to).all(MAX_OCCURRENCES);
    if found.limited {
        return None;
    }
    Some(
        found
            .dates
            .into_iter()
            .map(|d| match component.start {
                Moment::Date(_) => Moment::Date(d.date_naive()),
                Moment::Time(_) => Moment::Time(d.with_timezone(&tz)),
            })
            .collect(),
    )
}

fn when(start: Moment, length: Duration) -> When {
    match start {
        Moment::Date(start) => When::AllDay {
            start,
            end: start + length,
        },
        Moment::Time(start) => {
            let start = start.with_timezone(&Utc);
            When::Timed {
                start,
                end: start + length,
            }
        }
    }
}

/// What an iCalendar text holds for a window.
#[derive(Debug, Default)]
pub struct Read {
    pub events: Vec<CalendarEvent>,
    /// Entries that could not be read, so `events` is not all there is.
    pub unreadable: usize,
}

/// A change to a series from one occurrence on.
struct Onwards<'a> {
    from: i64,
    shift: Duration,
    by: &'a Component,
}

/// The events of an iCalendar text that fall in the window, series written out. `local`
/// is the zone of times that name none.
pub fn read_ics(text: &str, calendar: &str, window: Window, local: Tz) -> Read {
    let raw = events(text);
    let components: Vec<Component> = raw.iter().filter_map(|p| component(p, local)).collect();
    let mut unreadable = raw.len() - components.len();
    let replaced: HashSet<(&str, i64)> = components
        .iter()
        .filter_map(|c| Some((c.uid.as_str(), key(c.replaces.as_ref()?))))
        .collect();
    let mut changes: HashMap<&str, Vec<Onwards>> = HashMap::new();
    for by in components.iter().filter(|c| c.onwards) {
        if let Some(old) = &by.replaces {
            changes.entry(by.uid.as_str()).or_default().push(Onwards {
                from: key(old),
                shift: Duration::seconds(key(&by.start) - key(old)),
                by,
            });
        }
    }
    let mut found = Vec::new();
    let mut add = |of: &Component, start: Moment| {
        let when = when(start, of.length);
        if window.overlaps(&when) {
            found.push(CalendarEvent {
                title: of.title.clone(),
                location: of.location.clone(),
                calendar: calendar.to_string(),
                when,
            });
        }
    };
    for component in &components {
        let series = component.replaces.is_none()
            && (component.rule.is_some() || !component.extra.is_empty());
        if !series {
            if !component.cancelled {
                add(component, component.start);
            }
            continue;
        }
        if component.cancelled {
            continue;
        }
        let changes = changes.get(component.uid.as_str());
        // A later change can move occurrences into the window from outside it.
        let reach = changes
            .into_iter()
            .flatten()
            .map(|c| c.shift.abs())
            .max()
            .unwrap_or_else(Duration::zero);
        let wide = Window {
            from: window.from - reach,
            to: window.to + reach,
        };
        let mut moments = match &component.rule {
            Some(rule) => match starts(component, rule, wide) {
                Some(moments) => moments,
                None => {
                    unreadable += 1;
                    continue;
                }
            },
            None => vec![component.start],
        };
        moments.extend(component.extra.iter().copied());
        let excluded: HashSet<i64> = component.excluded.iter().map(key).collect();
        let mut seen = HashSet::new();
        for start in moments {
            let k = key(&start);
            if !seen.insert(k)
                || excluded.contains(&k)
                || replaced.contains(&(component.uid.as_str(), k))
            {
                continue;
            }
            let change = changes
                .into_iter()
                .flatten()
                .filter(|c| c.from < k)
                .max_by_key(|c| c.from);
            match change {
                Some(c) if c.by.cancelled => {}
                Some(c) => add(
                    c.by,
                    match start {
                        Moment::Date(date) => Moment::Date(date + c.shift),
                        Moment::Time(time) => Moment::Time(time + c.shift),
                    },
                ),
                None => add(component, start),
            }
        }
    }
    Read {
        events: found,
        unreadable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIENNA: Tz = chrono_tz::Europe::Vienna;

    fn utc(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn read(body: &str, from: &str, to: &str) -> Vec<(String, String)> {
        let text = format!("BEGIN:VCALENDAR\r\n{body}END:VCALENDAR\r\n");
        let window = Window {
            from: utc(from),
            to: utc(to),
        };
        let mut found: Vec<(String, String)> = read_ics(&text, "c", window, VIENNA)
            .events
            .into_iter()
            .map(|e| {
                let start = match e.when {
                    When::Timed { start, .. } => start.format("%d %H:%M").to_string(),
                    When::AllDay { start, end } => format!("{start}..{end}"),
                };
                (start, e.title)
            })
            .collect();
        found.sort();
        found
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn single_events_with_folding_escapes_and_alarms() {
        let body = "BEGIN:VEVENT\r\nUID:1\r\nSUMMARY:Dentist\\, do\r\n  not forget\r\n\
            DTSTART;TZID=Europe/Vienna:20261228T100000\r\nDURATION:PT30M\r\n\
            BEGIN:VALARM\r\nSUMMARY:alarm\r\nEND:VALARM\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:2\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261228\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:3\r\nSUMMARY:Elsewhere\r\nDTSTART:20270301T090000Z\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:4\r\nSUMMARY:Off\r\nSTATUS:CANCELLED\r\nDTSTART:20261228T090000Z\r\nEND:VEVENT\r\n";
        assert_eq!(
            read(body, "2026-12-28T00:00:00Z", "2026-12-29T00:00:00Z"),
            pairs(&[
                ("2026-12-28..2026-12-29", "Holiday"),
                ("28 09:00", "Dentist, do not forget"),
            ])
        );
    }

    #[test]
    fn changes_from_an_occurrence_on_hold_for_the_later_ones() {
        let body = "BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Old\r\nDTSTART:20261228T090000Z\r\n\
            RRULE:FREQ=DAILY\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:New\r\nRECURRENCE-ID;RANGE=THISANDFUTURE:20261229T090000Z\r\n\
            DTSTART:20261229T110000Z\r\nEND:VEVENT\r\n";
        assert_eq!(
            read(body, "2026-12-28T00:00:00Z", "2026-12-31T00:00:00Z"),
            pairs(&[
                ("28 09:00", "Old"),
                ("29 11:00", "New"),
                ("30 11:00", "New")
            ])
        );
    }

    #[test]
    fn unreadable_entries_are_counted_not_dropped_silently() {
        let body =
            "BEGIN:VEVENT\r\nUID:1\r\nSUMMARY:Good\r\nDTSTART:20261228T090000Z\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:2\r\nSUMMARY:Bad\r\nDTSTART:soon\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:3\r\nSUMMARY:Endless\r\nDTSTART:19700101T000000Z\r\n\
            RRULE:FREQ=SECONDLY\r\nEND:VEVENT\r\n";
        let window = Window {
            from: utc("2026-12-28T00:00:00Z"),
            to: utc("2026-12-29T00:00:00Z"),
        };
        let read = read_ics(body, "c", window, VIENNA);
        assert_eq!((read.events.len(), read.unreadable), (1, 2));
    }

    #[test]
    fn series_keep_their_clock_time_and_honour_exceptions() {
        let body = "BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Standup\r\n\
            DTSTART;TZID=Europe/Vienna:20260105T090000\r\nDTEND;TZID=Europe/Vienna:20260105T091500\r\n\
            RRULE:FREQ=DAILY;UNTIL=20260401\r\n\
            EXDATE;TZID=Europe/Vienna:20260329T090000\r\nEND:VEVENT\r\n\
            BEGIN:VEVENT\r\nUID:s\r\nSUMMARY:Standup moved\r\n\
            RECURRENCE-ID;TZID=Europe/Vienna:20260330T090000\r\n\
            DTSTART;TZID=Europe/Vienna:20260330T140000\r\nEND:VEVENT\r\n";
        // The clocks go forward on 29 March: 09:00 is 08:00 UTC before and 07:00 after.
        assert_eq!(
            read(body, "2026-03-28T00:00:00Z", "2026-04-01T00:00:00Z"),
            pairs(&[
                ("28 08:00", "Standup"),
                ("30 12:00", "Standup moved"),
                ("31 07:00", "Standup"),
            ])
        );
        let birthday =
            "BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Birthday\r\nDTSTART;VALUE=DATE:19900228\r\n\
            RRULE:FREQ=YEARLY\r\nEND:VEVENT\r\n";
        assert_eq!(
            read(birthday, "2026-02-28T00:00:00Z", "2026-03-01T00:00:00Z"),
            pairs(&[("2026-02-28..2026-03-01", "Birthday")])
        );
    }
}
