//! Claude and Codex side by side: where each limit stands, whether it will be reached
//! before it resets (at the average pace since the window started), and which one to use.

use chrono::{DateTime, Duration, Utc};
use lios_connector_sdk::{ProviderValues, UsageWindow};
use serde::Serialize;

use crate::store::Store;

/// Below this share of a window, the pace says too little to extrapolate.
const MIN_ELAPSED: f64 = 0.1;
/// The week's curve keeps the last reading of each bucket of this length.
const BUCKET_SECONDS: i64 = 2 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outlook {
    OnTrack,
    WillHit,
    LimitReached,
    TooEarly,
}

#[derive(Debug, Clone, Serialize)]
pub struct Limit {
    pub label: String,
    pub used_percent: f64,
    pub resets_at: Option<DateTime<Utc>>,
    /// Share of the window that had passed when `used_percent` was read, 0 to 1.
    pub elapsed: Option<f64>,
    pub outlook: Option<Outlook>,
    pub projected_percent: Option<f64>,
    pub hits_at: Option<DateTime<Utc>>,
    /// Where the projection ends: `[share of the window, percent]`.
    pub projection: Option<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Provider {
    pub provider: String,
    /// Only current values take part in the recommendation.
    pub current: bool,
    pub session: Option<Limit>,
    pub week: Option<Limit>,
    /// Per-model windows, only those reached or about to be.
    pub extra: Vec<Limit>,
    /// The week so far: `[share of the window, percent]`, oldest first.
    pub history: Vec<[f64; 2]>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Advice {
    /// Only one provider has current values, and it has room.
    Fine,
    BothFine,
    /// `provider` has room; `other` is running out.
    Use,
    RunningOut,
    BothRunningOut,
    Blocked,
    BothBlocked,
}

#[derive(Debug, Serialize)]
pub struct Recommendation {
    pub advice: Advice,
    /// The one to use (or, when blocked, the one that is back first).
    pub provider: String,
    pub other: Option<String>,
    /// The limit that causes the advice: "session" or "week".
    pub window: Option<&'static str>,
    /// When that limit is reached, or when `provider` is back.
    pub at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
pub struct Overview {
    pub providers: Vec<Provider>,
    pub recommendation: Option<Recommendation>,
}

fn length(label: &str) -> Option<Duration> {
    match label {
        "Current session" | "5-hour" => Some(Duration::hours(5)),
        "Weekly" => Some(Duration::days(7)),
        _ if label.starts_with("Current week") => Some(Duration::days(7)),
        _ => None,
    }
}

/// `None` when the window has no usage figure or has reset since it was read.
pub fn limit(window: &UsageWindow, read_at: DateTime<Utc>, now: DateTime<Utc>) -> Option<Limit> {
    let used = window.used_percent?;
    if window.resets_at.is_some_and(|reset| reset <= now) {
        return None;
    }
    let mut limit = Limit {
        label: window.label.clone(),
        used_percent: used,
        resets_at: window.resets_at,
        elapsed: None,
        outlook: (used >= 100.0).then_some(Outlook::LimitReached),
        projected_percent: None,
        hits_at: None,
        projection: None,
    };
    let (Some(reset), Some(length)) = (window.resets_at, length(&window.label)) else {
        return Some(limit);
    };
    let start = reset - length;
    let seconds = (read_at - start).num_seconds() as f64;
    let share = seconds / length.num_seconds() as f64;
    limit.elapsed = Some(share.clamp(0.0, 1.0));
    if used >= 100.0 {
        return Some(limit);
    }
    if !(MIN_ELAPSED..=1.0).contains(&share) {
        limit.outlook = Some(Outlook::TooEarly);
        return Some(limit);
    }
    let projected = used / share;
    limit.projected_percent = Some(projected);
    if projected < 100.0 {
        limit.outlook = Some(Outlook::OnTrack);
        limit.projection = Some([1.0, projected]);
    } else {
        limit.outlook = Some(Outlook::WillHit);
        limit.hits_at = Some(start + Duration::seconds((seconds * 100.0 / used) as i64));
        limit.projection = Some([share * 100.0 / used, 100.0]);
    }
    Some(limit)
}

/// The week's readings so far, as points of the graph.
fn history(
    store: &Store,
    provider: &str,
    label: &str,
    resets_at: DateTime<Utc>,
) -> Result<Vec<[f64; 2]>, rusqlite::Error> {
    let Some(length) = length(label) else {
        return Ok(Vec::new());
    };
    let start = resets_at - length;
    let mut points: Vec<(i64, [f64; 2])> = Vec::new();
    for row in store.ok_since(provider, start)? {
        let used = row.values.as_ref().and_then(|values| {
            let window = values.windows.iter().find(|w| w.label == label)?;
            window.used_percent
        });
        let Some(used) = used else { continue };
        let seconds = (row.fetched_at - start).num_seconds();
        let point = [seconds as f64 / length.num_seconds() as f64, used];
        match points.last_mut() {
            Some((bucket, last)) if *bucket == seconds / BUCKET_SECONDS => *last = point,
            _ => points.push((seconds / BUCKET_SECONDS, point)),
        }
    }
    Ok(points.into_iter().map(|(_, point)| point).collect())
}

pub fn provider(
    store: &Store,
    name: &str,
    values: &ProviderValues,
    read_at: DateTime<Utc>,
    current: bool,
    now: DateTime<Utc>,
) -> Result<Provider, rusqlite::Error> {
    let mut result = Provider {
        provider: name.to_string(),
        current,
        session: None,
        week: None,
        extra: Vec::new(),
        history: Vec::new(),
    };
    for window in &values.windows {
        let Some(limit) = limit(window, read_at, now) else {
            continue;
        };
        match window.label.as_str() {
            "Current session" | "5-hour" => result.session = Some(limit),
            "Current week" | "Weekly" => result.week = Some(limit),
            _ if matches!(
                limit.outlook,
                Some(Outlook::WillHit | Outlook::LimitReached)
            ) =>
            {
                result.extra.push(limit)
            }
            _ => {}
        }
    }
    if let Some((label, reset)) = result
        .week
        .as_ref()
        .and_then(|week| Some((week.label.clone(), week.resets_at?)))
    {
        result.history = history(store, name, &label, reset)?;
    }
    Ok(result)
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Fine,
    RunningOut,
    Blocked,
}

/// The state of a provider, with the limit and time behind it.
fn state(provider: &Provider) -> (State, Option<&'static str>, Option<DateTime<Utc>>) {
    let limits = [("session", &provider.session), ("week", &provider.week)];
    let with = |outlook: Outlook| {
        limits.iter().filter_map(move |(name, limit)| {
            let limit = limit.as_ref()?;
            (limit.outlook == Some(outlook)).then_some((*name, limit))
        })
    };
    // Back only when the last of the reached limits has reset.
    if let Some((name, limit)) = with(Outlook::LimitReached).max_by_key(|(_, l)| l.resets_at) {
        return (State::Blocked, Some(name), limit.resets_at);
    }
    if let Some((name, limit)) = with(Outlook::WillHit).min_by_key(|(_, l)| l.hits_at) {
        return (State::RunningOut, Some(name), limit.hits_at);
    }
    (State::Fine, None, None)
}

pub fn recommend(providers: &[Provider]) -> Option<Recommendation> {
    let states: Vec<_> = providers
        .iter()
        .filter(|p| p.current && (p.session.is_some() || p.week.is_some()))
        .map(|p| (p.provider.clone(), state(p)))
        .collect();
    let build = |advice, provider: &str, other: Option<&str>, window, at| {
        Some(Recommendation {
            advice,
            provider: provider.to_string(),
            other: other.map(str::to_string),
            window,
            at,
        })
    };
    match states.as_slice() {
        [(name, (state, window, at))] => {
            let advice = match state {
                State::Fine => Advice::Fine,
                State::RunningOut => Advice::RunningOut,
                State::Blocked => Advice::Blocked,
            };
            build(advice, name, None, *window, *at)
        }
        [first, second] => {
            // `good` is the better of the two; on a tie, the one that lasts longer
            // or is back sooner.
            let rank = |s: State| match s {
                State::Fine => 0,
                State::RunningOut => 1,
                State::Blocked => 2,
            };
            let (a, b) = (first.1, second.1);
            let second_wins = match rank(b.0).cmp(&rank(a.0)) {
                std::cmp::Ordering::Less => true,
                std::cmp::Ordering::Greater => false,
                std::cmp::Ordering::Equal => match a.0 {
                    State::Fine => false,
                    State::RunningOut => b.2 > a.2,
                    State::Blocked => b.2 < a.2,
                },
            };
            let (good, bad) = if second_wins {
                (second, first)
            } else {
                (first, second)
            };
            let (name, other) = (good.0.as_str(), Some(bad.0.as_str()));
            match (good.1 .0, bad.1 .0) {
                (State::Fine, State::Fine) => build(Advice::BothFine, name, other, None, None),
                (State::RunningOut, State::RunningOut) => {
                    build(Advice::BothRunningOut, name, other, good.1 .1, good.1 .2)
                }
                (State::Blocked, _) => {
                    build(Advice::BothBlocked, name, other, good.1 .1, good.1 .2)
                }
                _ => build(Advice::Use, name, other, bad.1 .1, bad.1 .2),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    /// A session from 10:00 to 15:00, read at `time`.
    fn session(used: f64, time: &str) -> Limit {
        let window = UsageWindow {
            label: "Current session".to_string(),
            used_percent: Some(used),
            resets_at: Some(at("2026-01-01T15:00:00Z")),
            ..Default::default()
        };
        limit(&window, at(time), at(time)).unwrap()
    }

    fn with(name: &str, used: f64) -> Provider {
        Provider {
            provider: name.to_string(),
            current: true,
            session: Some(session(used, "2026-01-01T12:30:00Z")),
            week: None,
            extra: Vec::new(),
            history: Vec::new(),
        }
    }

    fn advice(a: f64, b: f64) -> (Advice, String) {
        let result = recommend(&[with("claude", a), with("codex", b)]).unwrap();
        (result.advice, result.provider)
    }

    #[test]
    fn projects_the_average_pace_to_the_reset() {
        let slow = session(20.0, "2026-01-01T12:30:00Z");
        assert_eq!(slow.outlook, Some(Outlook::OnTrack));
        assert_eq!(slow.projection, Some([1.0, 40.0]));

        // 80% in 2h30m: 100% after 3h07m30s.
        let fast = session(80.0, "2026-01-01T12:30:00Z");
        assert_eq!(fast.outlook, Some(Outlook::WillHit));
        assert_eq!(fast.hits_at, Some(at("2026-01-01T13:07:30Z")));
        assert_eq!(fast.projection, Some([0.625, 100.0]));
    }

    #[test]
    fn says_nothing_it_cannot_know() {
        let early = session(5.0, "2026-01-01T10:10:00Z");
        assert_eq!(early.outlook, Some(Outlook::TooEarly));
        let window = UsageWindow {
            label: "Current session".to_string(),
            used_percent: Some(50.0),
            resets_at: Some(at("2026-01-01T15:00:00Z")),
            ..Default::default()
        };
        let after = at("2026-01-01T15:00:01Z");
        assert!(limit(&window, after, after).is_none());
    }

    #[test]
    fn recommends_the_one_with_room() {
        assert_eq!(advice(20.0, 30.0), (Advice::BothFine, "claude".into()));
        assert_eq!(advice(80.0, 30.0), (Advice::Use, "codex".into()));
        assert_eq!(advice(80.0, 100.0), (Advice::Use, "claude".into()));
        // 60% lasts longer than 80% at the same point of the window.
        assert_eq!(advice(80.0, 60.0), (Advice::BothRunningOut, "codex".into()));
        assert_eq!(advice(100.0, 100.0).0, Advice::BothBlocked);
    }

    #[test]
    fn leaves_out_values_that_are_not_current() {
        let mut old = with("codex", 10.0);
        old.current = false;
        let result = recommend(&[with("claude", 80.0), old]).unwrap();
        assert_eq!(result.advice, Advice::RunningOut);
        assert_eq!(result.provider, "claude");
    }
}
