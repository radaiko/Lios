//! In-memory state for the "connect Codex" device-code flow.
//!
//! The app starts a flow (POST), gets a verification URL and user code, and polls the
//! flow id until it is connected. Tokens are written straight to the token file by the
//! connector's auth store; they never pass through the API or the history database.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Duration, Utc};
use lios_connector_sdk::{ConnectorError, ErrorKind};
use lios_connectors::codex::{
    exchange_device_code, poll_device_authorization, request_device_code, CodexAuthStore,
    CodexEndpoints, DevicePoll,
};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct ConnectStart {
    pub flow_id: String,
    pub verification_url: String,
    pub user_code: String,
    pub interval_seconds: u64,
    pub expires_in_seconds: u64,
}

#[derive(Debug, Clone)]
pub enum ConnectStatus {
    Pending {
        verification_url: String,
        user_code: String,
        interval_seconds: u64,
    },
    Connected,
    Expired,
    Failed(String),
    Unknown,
}

#[derive(Debug, Clone)]
struct PendingFlow {
    device_auth_id: String,
    user_code: String,
    verification_url: String,
    interval_seconds: u64,
    expires_at: DateTime<Utc>,
}

pub struct CodexConnectManager {
    store: CodexAuthStore,
    endpoints: CodexEndpoints,
    pending: Mutex<HashMap<String, PendingFlow>>,
    seq: AtomicU64,
}

impl CodexConnectManager {
    pub fn new(store: CodexAuthStore, endpoints: CodexEndpoints) -> Self {
        Self {
            store,
            endpoints,
            pending: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
        }
    }

    pub async fn start(
        &self,
        http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<ConnectStart, ConnectorError> {
        let device = request_device_code(http, &self.endpoints).await?;
        let mut pending = self.pending.lock().await;
        pending.retain(|_, flow| flow.expires_at > now);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let flow_id = format!("{:x}{seq:x}", now.timestamp_millis());
        let expires_at = now + Duration::seconds(device.expires_in_seconds as i64);
        pending.insert(
            flow_id.clone(),
            PendingFlow {
                device_auth_id: device.device_auth_id,
                user_code: device.user_code.clone(),
                verification_url: device.verification_url.clone(),
                interval_seconds: device.interval_seconds,
                expires_at,
            },
        );
        Ok(ConnectStart {
            flow_id,
            verification_url: device.verification_url,
            user_code: device.user_code,
            interval_seconds: device.interval_seconds,
            expires_in_seconds: device.expires_in_seconds,
        })
    }

    pub async fn poll(
        &self,
        http: &reqwest::Client,
        flow_id: &str,
        now: DateTime<Utc>,
    ) -> ConnectStatus {
        let flow = {
            let mut pending = self.pending.lock().await;
            match pending.get(flow_id) {
                None => return ConnectStatus::Unknown,
                Some(flow) if flow.expires_at <= now => {
                    pending.remove(flow_id);
                    return ConnectStatus::Expired;
                }
                Some(flow) => flow.clone(),
            }
        };

        match poll_device_authorization(
            http,
            &self.endpoints,
            &flow.device_auth_id,
            &flow.user_code,
        )
        .await
        {
            Ok(DevicePoll::Pending) => ConnectStatus::Pending {
                verification_url: flow.verification_url,
                user_code: flow.user_code,
                interval_seconds: flow.interval_seconds,
            },
            Ok(DevicePoll::Authorized {
                authorization_code,
                code_verifier,
            }) => {
                let result = match exchange_device_code(
                    http,
                    &self.endpoints,
                    &authorization_code,
                    &code_verifier,
                )
                .await
                {
                    Ok(tokens) => self.store.save_tokens(&tokens).await.map(|_| ()),
                    Err(e) => Err(e),
                };
                self.pending.lock().await.remove(flow_id);
                match result {
                    Ok(()) => ConnectStatus::Connected,
                    Err(e) => ConnectStatus::Failed(e.message),
                }
            }
            Err(e) if matches!(e.kind, ErrorKind::Network | ErrorKind::RateLimited) => {
                // Keep the pending flow so the next poll can finish the login.
                ConnectStatus::Pending {
                    verification_url: flow.verification_url,
                    user_code: flow.user_code,
                    interval_seconds: flow.interval_seconds,
                }
            }
            Err(e) => {
                self.pending.lock().await.remove(flow_id);
                ConnectStatus::Failed(e.message)
            }
        }
    }
}
