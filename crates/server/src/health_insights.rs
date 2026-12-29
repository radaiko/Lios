//! Sleep, steps and the weight trend, each compared with the person's own usual (the
//! last 28 days), and the one thing worth saying about today.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::Serialize;

use crate::store::HealthMeasurement;

/// Days that make up "your usual".
const USUAL_DAYS: i64 = 28;
/// Fewer earlier days than this say nothing about a usual.
const MIN_USUAL_DAYS: usize = 7;
/// Sleep samples closer together than this belong to one sleep.
const SLEEP_GAP_MINUTES: i64 = 90;
const CHART_NIGHTS: usize = 14;
/// Less time asleep than this gets no score.
const MIN_SCORED_MINUTES: i64 = 180;

pub const STEPS_METRIC: &str = "steps";
pub const SLEEP_METRICS: [&str; 4] = ["sleep_asleep", "sleep_core", "sleep_deep", "sleep_rem"];

#[derive(Debug, Clone, Serialize)]
pub struct Night {
    /// The date of waking up.
    pub date: NaiveDate,
    /// Minutes after noon of the day before `date`.
    pub bed_offset: i64,
    pub wake_offset: i64,
    pub asleep_minutes: i64,
    pub deep_minutes: Option<i64>,
    pub rem_minutes: Option<i64>,
    /// 0 to 100, computed by Lios; `None` for a night too short to judge.
    pub score: Option<u8>,
}

#[derive(Debug, Serialize)]
pub struct UsualNight {
    pub bed_offset: i64,
    pub wake_offset: i64,
    pub asleep_minutes: i64,
}

#[derive(Debug, Serialize)]
pub struct Sleep {
    /// The most recent nights, oldest first.
    pub nights: Vec<Night>,
    /// The night that ended today, if it has been uploaded.
    pub last_night: Option<Night>,
    pub usual: Option<UsualNight>,
}

#[derive(Debug, Serialize)]
pub struct Steps {
    /// `None` when nothing for today has arrived.
    pub today: Option<i64>,
    /// When the phone last reported; today's figures are as of then.
    pub as_of: Option<DateTime<Utc>>,
    pub usual_by_now: Option<i64>,
    pub usual_total: Option<i64>,
    /// `[hour of the day, steps so far]`.
    pub today_curve: Vec<[f64; 2]>,
    pub usual_curve: Vec<[f64; 2]>,
}

#[derive(Debug, Serialize)]
pub struct WeightTrend {
    /// Change of the smoothed weight over `days`.
    pub delta: f64,
    pub days: i64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Headline {
    ShortNight,
    QuietDay,
    WeightDown,
    WeightUp,
    ActiveDay,
    LongNight,
    Normal,
    /// Not enough history for a usual yet.
    Learning,
}

fn median(mut values: Vec<i64>) -> i64 {
    values.sort_unstable();
    let middle = values.len() / 2;
    if values.len() % 2 == 1 {
        values[middle]
    } else {
        (values[middle - 1] + values[middle]) / 2
    }
}

/// Minutes after local noon of the day before `date`.
fn offset(at: DateTime<Utc>, date: NaiveDate, tz: Tz) -> i64 {
    let local = at.with_timezone(&tz).naive_local();
    let noon = NaiveTime::from_hms_opt(12, 0, 0).expect("noon is a valid time");
    (local - (date - Duration::days(1)).and_time(noon)).num_minutes()
}

/// Length of the union of the intervals, in minutes: two devices recording the same
/// sleep must not count twice.
fn union_minutes(mut intervals: Vec<(DateTime<Utc>, DateTime<Utc>)>) -> i64 {
    intervals.sort();
    let mut total = Duration::zero();
    let mut reached: Option<DateTime<Utc>> = None;
    for (start, end) in intervals {
        let from = reached.map_or(start, |r| r.max(start));
        if end > from {
            total += end - from;
        }
        reached = Some(reached.map_or(end, |r| r.max(end)));
    }
    total.num_minutes()
}

/// Lios's own sleep score (docs/design.md, "Sleep score"). Each part is 0 to 1:
/// time asleep (weight 60): 0 at 4 h, full from 7 to 9 h, 0 again at 13 h;
/// continuity (20): full up to 10 min of gaps, 0 from 70 min;
/// deep and REM (10 each): full from 13 % and 20 % of the minutes with a stage.
/// Without stage data the first two are scaled up to 100.
/// `stages` are `(staged, deep, rem)` minutes.
fn score(asleep: i64, gaps: i64, stages: Option<(i64, i64, i64)>) -> Option<u8> {
    if asleep < MIN_SCORED_MINUTES {
        return None;
    }
    let part = |value: f64| value.clamp(0.0, 1.0);
    let minutes = asleep as f64;
    let duration = part((minutes - 240.0) / 180.0).min(part((780.0 - minutes) / 240.0));
    let continuity = part((70.0 - gaps as f64) / 60.0);
    let mut points = 60.0 * duration + 20.0 * continuity;
    let mut of = 80.0;
    if let Some((staged, deep, rem)) = stages.filter(|s| s.0 > 0) {
        points += 10.0 * part(deep as f64 / staged as f64 / 0.13);
        points += 10.0 * part(rem as f64 / staged as f64 / 0.20);
        of += 20.0;
    }
    Some((100.0 * points / of).round() as u8)
}

type Sample<'a> = (DateTime<Utc>, DateTime<Utc>, &'a str);

/// One night per wake-up date: the longest sleep whose middle is at night, so that
/// naps are left out.
pub(crate) fn nights(samples: &[HealthMeasurement], tz: Tz) -> Vec<Night> {
    let mut intervals: Vec<Sample> = samples
        .iter()
        .map(|m| {
            let end = m.measured_at + Duration::seconds((m.value * 60.0) as i64);
            (m.measured_at, end, m.metric.as_str())
        })
        .collect();
    intervals.sort();
    let mut sleeps: Vec<(DateTime<Utc>, Vec<Sample>)> = Vec::new();
    for sample in intervals {
        match sleeps.last_mut() {
            Some((end, parts)) if sample.0 - *end <= Duration::minutes(SLEEP_GAP_MINUTES) => {
                *end = (*end).max(sample.1);
                parts.push(sample);
            }
            _ => sleeps.push((sample.1, vec![sample])),
        }
    }
    let mut per_date: BTreeMap<NaiveDate, Night> = BTreeMap::new();
    for (end, parts) in sleeps {
        let start = parts[0].0;
        let middle = (start + (end - start) / 2).with_timezone(&tz).hour();
        if (12..20).contains(&middle) {
            continue;
        }
        let date = end.with_timezone(&tz).date_naive();
        let minutes_of = |metrics: &[&str]| {
            union_minutes(
                parts
                    .iter()
                    .filter(|p| metrics.contains(&p.2))
                    .map(|p| (p.0, p.1))
                    .collect(),
            )
        };
        let asleep = minutes_of(&SLEEP_METRICS);
        let deep = minutes_of(&["sleep_deep"]);
        let rem = minutes_of(&["sleep_rem"]);
        let staged = minutes_of(&["sleep_core", "sleep_deep", "sleep_rem"]);
        // Time between falling asleep and waking up that no sample covers. Awake
        // samples are not uploaded, so this is all there is to see of interruptions.
        let gaps = (end - start).num_minutes() - asleep;
        let night = Night {
            date,
            bed_offset: offset(start, date, tz),
            wake_offset: offset(end, date, tz),
            asleep_minutes: asleep,
            deep_minutes: Some(deep).filter(|m| *m > 0),
            rem_minutes: Some(rem).filter(|m| *m > 0),
            score: score(asleep, gaps, Some((staged, deep, rem))),
        };
        if per_date
            .get(&date)
            .is_none_or(|other| other.asleep_minutes < night.asleep_minutes)
        {
            per_date.insert(date, night);
        }
    }
    per_date.into_values().collect()
}

pub fn sleep(samples: &[HealthMeasurement], now: DateTime<Utc>, tz: Tz) -> Option<Sleep> {
    let nights = nights(samples, tz);
    if nights.is_empty() {
        return None;
    }
    let today = now.with_timezone(&tz).date_naive();
    let last_night = nights.iter().find(|n| n.date == today).cloned();
    let earlier: Vec<&Night> = nights
        .iter()
        .filter(|n| n.date < today && n.date >= today - Duration::days(USUAL_DAYS))
        .collect();
    let usual = (earlier.len() >= MIN_USUAL_DAYS).then(|| UsualNight {
        bed_offset: median(earlier.iter().map(|n| n.bed_offset).collect()),
        wake_offset: median(earlier.iter().map(|n| n.wake_offset).collect()),
        asleep_minutes: median(earlier.iter().map(|n| n.asleep_minutes).collect()),
    });
    let shown = nights.len().saturating_sub(CHART_NIGHTS);
    Some(Sleep {
        nights: nights[shown..].to_vec(),
        last_night,
        usual,
    })
}

/// `samples` are hourly totals, `as_of` the last upload.
pub fn steps(
    samples: &[HealthMeasurement],
    as_of: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    tz: Tz,
) -> Option<Steps> {
    if samples.is_empty() {
        return None;
    }
    let today = now.with_timezone(&tz).date_naive();
    let mut days: BTreeMap<NaiveDate, [i64; 24]> = BTreeMap::new();
    for sample in samples {
        let local = sample.measured_at.with_timezone(&tz);
        let hours = days.entry(local.date_naive()).or_insert([0; 24]);
        hours[local.hour() as usize] += sample.value.round() as i64;
    }
    // Today counts as reported once the phone has checked in today and the steps are
    // not just absent altogether (no access, or a phone left unused for days).
    let reported = as_of.filter(|at| at.with_timezone(&tz).date_naive() == today);
    let recent = days.keys().any(|d| *d >= today - Duration::days(2));
    let hours = days
        .get(&today)
        .copied()
        .or_else(|| (reported.is_some() && recent).then_some([0; 24]));
    // The time of day the figures stand for.
    let time = reported.map(|at| {
        let local = at.with_timezone(&tz);
        f64::from(local.hour()) + f64::from(local.minute()) / 60.0
    });

    let mut today_curve = Vec::new();
    let mut total = None;
    if let (Some(hours), Some(time)) = (hours, time) {
        today_curve.push([0.0, 0.0]);
        let mut sum = 0;
        for (hour, steps) in hours.iter().enumerate() {
            if hour as f64 >= time {
                break;
            }
            sum += steps;
            today_curve.push([(hour as f64 + 1.0).min(time), sum as f64]);
        }
        total = Some(hours.iter().sum());
    }

    let earlier: Vec<&[i64; 24]> = days
        .range(today - Duration::days(USUAL_DAYS)..today)
        .map(|(_, hours)| hours)
        .collect();
    let mut usual_curve = Vec::new();
    if earlier.len() >= MIN_USUAL_DAYS {
        usual_curve.push([0.0, 0.0]);
        for hour in 0..24 {
            let so_far = earlier.iter().map(|d| d[..=hour].iter().sum()).collect();
            usual_curve.push([hour as f64 + 1.0, median(so_far) as f64]);
        }
    }
    let usual_by_now = time.filter(|_| !usual_curve.is_empty()).map(|time| {
        let hour = (time.floor() as usize).min(23);
        let (from, to) = (usual_curve[hour][1], usual_curve[hour + 1][1]);
        (from + (to - from) * (time - hour as f64)).round() as i64
    });
    Some(Steps {
        today: total,
        as_of: reported,
        usual_by_now,
        usual_total: usual_curve.last().map(|p| p[1] as i64),
        today_curve,
        usual_curve,
    })
}

/// Weight smoothed over about a week, one value per measurement, oldest first.
pub fn smoothed(measurements: &[HealthMeasurement]) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::with_capacity(measurements.len());
    for (index, m) in measurements.iter().enumerate() {
        let value = match out.last() {
            None => m.value,
            Some(previous) => {
                let days = (m.measured_at - measurements[index - 1].measured_at).num_seconds()
                    as f64
                    / 86_400.0;
                // A second reading on the same day still counts for something.
                let weight = 1.0 - (-days.max(0.25) / 7.0).exp();
                previous + weight * (m.value - previous)
            }
        };
        out.push(value);
    }
    out
}

/// How the smoothed weight moved over the last 30 days; needs two weeks of readings.
pub fn weight_trend(measurements: &[HealthMeasurement], now: DateTime<Utc>) -> Option<WeightTrend> {
    let smooth = smoothed(measurements);
    let latest = measurements.last()?;
    let from = now - Duration::days(30);
    if latest.measured_at < now - Duration::days(7) {
        return None;
    }
    // The last value before the window, or the first one inside it.
    let start = measurements
        .iter()
        .rposition(|m| m.measured_at <= from)
        .unwrap_or(0);
    let days = (latest.measured_at - measurements[start].measured_at.max(from)).num_days();
    let change = smooth.last()? - smooth[start];
    (days >= 14 && change.is_finite()).then(|| WeightTrend {
        delta: (change * 10.0).round() / 10.0,
        days,
    })
}

/// The most unusual thing about today.
pub fn headline(
    sleep: Option<&Sleep>,
    steps: Option<&Steps>,
    weight: Option<&WeightTrend>,
) -> Option<Headline> {
    if sleep.is_none() && steps.is_none() && weight.is_none() {
        return None;
    }
    let night = sleep.and_then(|s| {
        Some(s.last_night.as_ref()?.asleep_minutes - s.usual.as_ref()?.asleep_minutes)
    });
    let pace = steps.and_then(|s| {
        let usual = s.usual_by_now?;
        // Early in the day there is too little to compare.
        (usual >= 1500).then(|| s.today.map(|today| today as f64 / usual as f64))?
    });
    let shift = weight.map_or(0.0, |w| w.delta);
    Some(if night.is_some_and(|d| d <= -60) {
        Headline::ShortNight
    } else if pace.is_some_and(|p| p < 0.7) {
        Headline::QuietDay
    } else if shift <= -1.0 {
        Headline::WeightDown
    } else if shift >= 1.0 {
        Headline::WeightUp
    } else if pace.is_some_and(|p| p > 1.3) {
        Headline::ActiveDay
    } else if night.is_some_and(|d| d >= 60) {
        Headline::LongNight
    } else if sleep.is_some_and(|s| s.usual.is_some())
        || steps.is_some_and(|s| s.usual_total.is_some())
        || weight.is_some()
    {
        Headline::Normal
    } else {
        Headline::Learning
    })
}

/// Local midnight `days` before today, for limiting what is read.
pub fn since(now: DateTime<Utc>, tz: Tz, days: i64) -> DateTime<Utc> {
    let date = now.with_timezone(&tz).date_naive() - Duration::days(days);
    tz.from_local_datetime(&date.and_time(NaiveTime::MIN))
        .earliest()
        .map_or(now - Duration::days(days), |at| at.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn sample(metric: &str, start: DateTime<Utc>, value: f64) -> HealthMeasurement {
        HealthMeasurement {
            client_id: format!("{metric}{start}"),
            metric: metric.to_string(),
            value,
            unit: String::new(),
            measured_at: start,
        }
    }

    /// `count` nights before 2026-03-20, 23:00 to 07:00, then `last` minutes.
    fn nights_then(count: i64, last: f64) -> Vec<HealthMeasurement> {
        let bed = at("2026-03-19T23:00:00Z");
        (1..=count)
            .map(|n| sample("sleep_asleep", bed - Duration::days(n), 480.0))
            .chain([sample("sleep_asleep", bed, last)])
            .collect()
    }

    #[test]
    fn compares_last_night_with_the_usual() {
        let result = sleep(&nights_then(10, 330.0), at("2026-03-20T09:00:00Z"), Tz::UTC).unwrap();
        let usual = result.usual.as_ref().unwrap();
        assert_eq!((usual.bed_offset, usual.asleep_minutes), (660, 480));
        assert_eq!(result.last_night.as_ref().unwrap().asleep_minutes, 330);
        assert_eq!(result.last_night.as_ref().unwrap().score, Some(63));
        assert_eq!(result.nights.last().unwrap().score, Some(63));
        assert_eq!(result.nights[0].score, Some(100));
        assert_eq!(
            headline(Some(&result), None, None),
            Some(Headline::ShortNight)
        );
    }

    #[test]
    fn counts_overlapping_sources_once_and_leaves_naps_out() {
        let samples = [
            sample("sleep_asleep", at("2026-03-19T23:00:00Z"), 420.0),
            sample("sleep_deep", at("2026-03-20T01:00:00Z"), 60.0),
            sample("sleep_asleep", at("2026-03-20T14:00:00Z"), 60.0),
        ];
        let result = sleep(&samples, at("2026-03-20T18:00:00Z"), Tz::UTC).unwrap();
        assert_eq!(result.nights.len(), 1);
        assert_eq!(result.nights[0].asleep_minutes, 420);
        assert_eq!(result.nights[0].deep_minutes, Some(60));
        assert!(result.usual.is_none());
    }

    /// A night of consecutive `(metric, minutes)` blocks, a metric of "" being a gap.
    fn scored(blocks: &[(&str, i64)]) -> Option<u8> {
        let mut start = at("2026-03-19T22:00:00Z");
        let mut samples = Vec::new();
        for &(metric, minutes) in blocks {
            if !metric.is_empty() {
                samples.push(sample(metric, start, minutes as f64));
            }
            start += Duration::minutes(minutes);
        }
        nights(&samples, Tz::UTC)[0].score
    }

    #[test]
    fn scores_the_length_of_a_night() {
        let of = |minutes| scored(&[("sleep_asleep", minutes)]);
        assert_eq!(of(179), None);
        assert_eq!(of(180), Some(25)); // continuity alone
        assert_eq!(of(240), Some(25));
        assert_eq!(of(330), Some(63));
        assert_eq!(of(420), Some(100));
        assert_eq!(of(540), Some(100));
        assert_eq!(of(660), Some(63));
        assert_eq!(of(780), Some(25));
    }

    #[test]
    fn scores_deep_and_rem_shares_when_there_are_stages() {
        let full = [("sleep_core", 320), ("sleep_deep", 60), ("sleep_rem", 100)];
        assert_eq!(scored(&full), Some(100));
        assert_eq!(scored(&[("sleep_core", 380), ("sleep_rem", 100)]), Some(90));
        assert_eq!(scored(&[("sleep_core", 420), ("sleep_deep", 60)]), Some(90));
        assert_eq!(scored(&[("sleep_core", 480)]), Some(80));
        // Half the deep share that counts as full.
        let little = [("sleep_core", 334), ("sleep_deep", 26), ("sleep_rem", 40)];
        assert_eq!(scored(&little), Some(83));
    }

    #[test]
    fn scores_gaps_within_a_night() {
        let broken = |gap| scored(&[("sleep_asleep", 240), ("", gap), ("sleep_asleep", 240)]);
        assert_eq!(broken(10), Some(100));
        assert_eq!(broken(40), Some(88));
        assert_eq!(broken(70), Some(75));
        assert_eq!(broken(90), Some(75));
    }

    #[test]
    fn compares_steps_with_the_usual_for_the_time_of_day() {
        let now = at("2026-03-20T12:00:00Z");
        let mut samples: Vec<HealthMeasurement> = (1..=7)
            .flat_map(|n| {
                let day = at("2026-03-20T00:00:00Z") - Duration::days(n);
                [8, 18].map(|h| sample("steps", day + Duration::hours(h), 4000.0))
            })
            .collect();
        samples.push(sample("steps", at("2026-03-20T08:00:00Z"), 1000.0));
        let result = steps(&samples, Some(now), now, Tz::UTC).unwrap();
        assert_eq!(result.today, Some(1000));
        assert_eq!(result.usual_by_now, Some(4000));
        assert_eq!(result.usual_total, Some(8000));
        assert_eq!(
            headline(None, Some(&result), None),
            Some(Headline::QuietDay)
        );

        // Nothing from today: unknown, not zero.
        let silent = steps(&samples[..14], None, now, Tz::UTC).unwrap();
        assert_eq!(silent.today, None);
        assert_eq!(silent.usual_by_now, None);
    }

    #[test]
    fn a_lone_step_sample_from_days_ago_has_nothing_to_show() {
        let now = at("2026-03-20T12:00:00Z");
        let samples = [sample("steps", now - Duration::days(5), 1200.0)];
        let result = steps(&samples, Some(now), now, Tz::UTC).unwrap();
        assert_eq!(result.today, None);
        assert!(result.today_curve.is_empty());
        assert!(result.usual_curve.is_empty());
    }

    #[test]
    fn a_single_heavy_reading_moves_the_trend_only_a_little() {
        let start = at("2026-03-01T07:00:00Z");
        let mut samples: Vec<HealthMeasurement> = (0..20)
            .map(|d| sample("weight", start + Duration::days(d), 80.0))
            .collect();
        samples.push(sample("weight", start + Duration::days(20), 82.0));
        let trend = weight_trend(&samples, start + Duration::days(20)).unwrap();
        assert_eq!(trend.delta, 0.3);
    }
}
