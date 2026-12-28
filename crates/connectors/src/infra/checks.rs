//! Generic HTTP service checks: is each configured address answering as expected.

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use lios_connector_sdk::{FindingKind, Severity};

use super::{transport_reason, Collector, Report};

pub const SOURCE: &str = "checks";
pub const DEFAULT_TIMEOUT_SECS: u64 = 10;
pub const MAX_TIMEOUT_SECS: u64 = 30;
const MAX_BODY: usize = 1024 * 1024;
const PARALLEL: usize = 8;

/// The HTTP statuses that count as healthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected {
    pub from: u16,
    pub to: u16,
}

impl Expected {
    /// `200` or `200-299`.
    pub fn parse(text: &str) -> Option<Self> {
        let (from, to) = text.split_once('-').unwrap_or((text, text));
        let status = |t: &str| t.trim().parse().ok().filter(|s| (100..=599).contains(s));
        let expected = Self {
            from: status(from)?,
            to: status(to)?,
        };
        (expected.from <= expected.to).then_some(expected)
    }

    fn contains(&self, status: u16) -> bool {
        (self.from..=self.to).contains(&status)
    }
}

impl Default for Expected {
    fn default() -> Self {
        Self { from: 200, to: 299 }
    }
}

#[derive(Clone)]
pub struct Check {
    pub name: String,
    pub url: String,
    pub expected: Expected,
    /// Text the body must contain.
    pub keyword: Option<String>,
    pub timeout: Duration,
    pub insecure: bool,
}

impl Check {
    /// A check whose settings cannot be run; it always fails.
    pub fn unusable(name: &str) -> Self {
        Self {
            name: name.to_string(),
            url: String::new(),
            expected: Expected::default(),
            keyword: None,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            insecure: false,
        }
    }
}

/// One request: `Ok` with the status, or why the check failed.
async fn run(check: &Check) -> Result<u16, String> {
    if check.url.is_empty() {
        return Err("no usable URL or expected status is set".to_string());
    }
    // A redirect is the answer when one is expected, and is followed otherwise.
    let redirects = if (300..400).any(|s| check.expected.contains(s)) {
        reqwest::redirect::Policy::none()
    } else {
        reqwest::redirect::Policy::limited(5)
    };
    let http = reqwest::Client::builder()
        .user_agent("lios-server")
        .timeout(check.timeout)
        .redirect(redirects)
        .referer(false)
        .danger_accept_invalid_certs(check.insecure)
        .build()
        .map_err(|_| "the check cannot be run".to_string())?;
    let reason = |e: reqwest::Error| {
        if e.is_timeout() {
            format!("timed out after {} s", check.timeout.as_secs())
        } else {
            transport_reason(&e).to_string()
        }
    };
    let mut response = http.get(&check.url).send().await.map_err(reason)?;
    let status = response.status().as_u16();
    if !check.expected.contains(status) {
        return Err(format!("HTTP {status}"));
    }
    if let Some(keyword) = check.keyword.as_deref() {
        let mut body = Vec::new();
        while body.len() < MAX_BODY {
            match response.chunk().await.map_err(reason)? {
                Some(chunk) => body.extend_from_slice(&chunk),
                None => break,
            }
        }
        if !String::from_utf8_lossy(&body).contains(keyword) {
            return Err(format!("HTTP {status}, the expected text is missing"));
        }
    }
    Ok(status)
}

/// Every check once. A check that fails is a finding, never an error of the source.
pub async fn read(checks: &[Check], now: DateTime<Utc>) -> Report {
    let results: Vec<_> = futures_util::stream::iter(checks.iter().cloned())
        .map(|check| async move {
            let started = Instant::now();
            let result = run(&check).await;
            let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            (check.name, result, latency)
        })
        .buffered(PARALLEL)
        .collect()
        .await;
    let mut out = Collector::new(SOURCE, now);
    for (name, result, latency) in results {
        let (severity, detail) = match result {
            Ok(status) => (Severity::Ok, format!("HTTP {status} in {latency} ms")),
            Err(reason) => (Severity::Failed, reason),
        };
        out.add(FindingKind::Service, name, severity, detail, None);
        if let Some(finding) = out.report.findings.last_mut() {
            finding.latency_ms = Some(latency);
        }
    }
    out.report
}
