//! The infrastructure poll: one loop per connector, so that a slow or failing source
//! never holds the others back. Read only.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use lios_connector_sdk::{ConnectorError, ErrorKind, FindingKind, InfraFinding, Severity};
use lios_connectors::infra::{checks, k3s, pbs, proxmox, truenas, Report};
use tokio::sync::oneshot;
use tracing::warn;

use crate::connectors::Registry;
use crate::infra_config::{Plan, Setup, INFRA};
use crate::infra_store::InfraState;
use crate::store::Store;

/// Covers fifty checks that all run into their timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(240);
const RECHECK_WAIT: Duration = Duration::from_secs(20);

pub struct InfraService {
    registry: Arc<Registry>,
    store: Arc<Store>,
    tz: Tz,
    /// One per connector, in the order of `INFRA`.
    polling: [tokio::sync::Mutex<()>; 5],
}

impl InfraService {
    pub fn new(registry: Arc<Registry>, store: Arc<Store>, tz: Tz) -> Self {
        Self {
            registry,
            store,
            tz,
            polling: Default::default(),
        }
    }

    /// Start the five loops.
    pub fn spawn(self: &Arc<Self>, interval: Duration) {
        for id in INFRA {
            let service = self.clone();
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    service.poll(id, Utc::now()).await;
                }
            });
        }
    }

    /// Poll now, after a settings change. A slow source carries on in the background.
    pub async fn recheck(self: Arc<Self>, id: &'static str) {
        let (done, wait) = oneshot::channel();
        tokio::spawn(async move {
            self.poll(id, Utc::now()).await;
            let _ = done.send(());
        });
        let _ = tokio::time::timeout(RECHECK_WAIT, wait).await;
    }

    pub async fn poll(&self, id: &str, now: DateTime<Utc>) {
        let Some(slot) = INFRA.iter().position(|i| *i == id) else {
            return;
        };
        let _running = self.polling[slot].lock().await;
        let Setup::Ready { target, plan } = self.registry.infra_setup(id) else {
            return;
        };
        let result = tokio::time::timeout(READ_TIMEOUT, read(plan, now))
            .await
            .unwrap_or_else(|_| Err(ConnectorError::network("reading timed out")));
        if let Err(e) = self.keep(id, target, result, now) {
            warn!(provider = id, error = %e, "failed to store the infrastructure state");
        }
    }

    fn keep(
        &self,
        id: &str,
        target: String,
        result: Result<Report, ConnectorError>,
        now: DateTime<Utc>,
    ) -> Result<(), rusqlite::Error> {
        // What another address said is not this one's.
        let before = self.store.infra_state(id)?.filter(|s| s.target == target);
        let state = match result {
            Ok(report) => {
                let complete = report.gaps.is_empty();
                let mut findings = report.findings;
                let previous = before.map(|s| s.findings).unwrap_or_default();
                carry_over(
                    &mut findings,
                    &previous,
                    &report.blind,
                    &report.ignored,
                    now,
                );
                let count = |severity| {
                    let n = findings.iter().filter(|f| f.severity == severity).count();
                    u32::try_from(n).unwrap_or(u32::MAX)
                };
                self.store.keep_infra_day(
                    id,
                    now.with_timezone(&self.tz).date_naive(),
                    count(Severity::Failed),
                    count(Severity::Warning),
                )?;
                if !complete {
                    warn!(provider = id, "incomplete: {}", report.gaps.join("; "));
                }
                InfraState {
                    target,
                    attempt_at: now,
                    outcome: if complete { "ok" } else { "failed" }.to_string(),
                    error: (!complete).then(|| format!("incomplete: {}", report.gaps.join("; "))),
                    fetched_at: Some(now),
                    findings,
                }
            }
            Err(e) => {
                warn!(provider = id, "unavailable: {e}");
                let outcome = if e.kind == ErrorKind::NotConnected {
                    "not_connected"
                } else {
                    "failed"
                };
                InfraState {
                    target,
                    attempt_at: now,
                    outcome: outcome.to_string(),
                    error: Some(e.message),
                    fetched_at: before.as_ref().and_then(|s| s.fetched_at),
                    findings: before.map(|s| s.findings).unwrap_or_default(),
                }
            }
        };
        self.store.put_infra_state(id, &state)
    }
}

/// Date a problem from when it was first seen, and keep the earlier problems of the
/// kinds an incomplete read may not have looked at, except those now left out.
fn carry_over(
    findings: &mut Vec<InfraFinding>,
    previous: &[InfraFinding],
    blind: &[FindingKind],
    ignored: &[(FindingKind, String)],
    now: DateTime<Utc>,
) {
    let same = |a: &InfraFinding, b: &InfraFinding| a.kind == b.kind && a.name == b.name;
    for finding in findings.iter_mut() {
        if finding.severity != Severity::Ok && finding.since.is_none() {
            finding.since = previous
                .iter()
                .find(|p| p.severity != Severity::Ok && same(p, finding))
                .and_then(|p| p.since)
                .or(Some(now));
        }
    }
    let missing: Vec<InfraFinding> = previous
        .iter()
        .filter(|p| p.severity != Severity::Ok && blind.contains(&p.kind))
        .filter(|p| !findings.iter().any(|f| same(f, p)))
        .filter(|p| !ignored.iter().any(|(k, n)| *k == p.kind && *n == p.name))
        .cloned()
        .collect();
    findings.extend(missing);
}

async fn read(plan: Plan, now: DateTime<Utc>) -> Result<Report, ConnectorError> {
    match plan {
        Plan::Checks(list) => Ok(checks::read(&list, now).await),
        Plan::Proxmox(api, percent) => proxmox::read(&api, percent, now).await,
        Plan::Pbs(api, limits) => pbs::read(&api, limits, now).await,
        Plan::K3s(api, options) => k3s::read(&api, &options, now).await,
        Plan::Truenas(api, percent) => truenas::read(&api, percent, now).await,
    }
}
