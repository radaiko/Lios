//! The "connect Claude" flow: one `claude auth login` process waiting for its code.
//!
//! The app starts a flow (POST), opens the sign-in URL, and posts back the code the
//! browser shows. The code goes straight to Claude Code; it is not stored or logged.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use lios_connector_sdk::ConnectorError;
use lios_connectors::claude::{ClaudeCli, ClaudeLogin};
use tokio::sync::Mutex;

pub const FLOW_TIMEOUT_SECONDS: u64 = 10 * 60;

pub struct ClaudeConnectManager {
    cli: ClaudeCli,
    pending: Arc<Mutex<Option<(String, ClaudeLogin)>>>,
    seq: AtomicU64,
}

impl ClaudeConnectManager {
    pub fn new(cli: ClaudeCli) -> Self {
        Self {
            cli,
            pending: Arc::new(Mutex::new(None)),
            seq: AtomicU64::new(1),
        }
    }

    /// Start a login, replacing (and killing) any earlier one. Returns flow id and URL.
    pub async fn start(&self) -> Result<(String, String), ConnectorError> {
        let mut pending = self.pending.lock().await;
        pending.take();
        let login = self.cli.start_login().await?;
        let url = login.url.clone();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let flow_id = format!("{:x}{seq:x}", Utc::now().timestamp_millis());
        *pending = Some((flow_id.clone(), login));

        let slot = self.pending.clone();
        let expired = flow_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(FLOW_TIMEOUT_SECONDS)).await;
            let mut pending = slot.lock().await;
            if pending.as_ref().is_some_and(|(id, _)| *id == expired) {
                pending.take();
            }
        });
        Ok((flow_id, url))
    }

    /// `None` when the flow is unknown, expired or already used.
    pub async fn submit(&self, flow_id: &str, code: &str) -> Option<Result<(), ConnectorError>> {
        let login = {
            let mut pending = self.pending.lock().await;
            if pending.as_ref()?.0 != flow_id {
                return None;
            }
            pending.take()?.1
        };
        Some(login.submit(code).await)
    }
}
