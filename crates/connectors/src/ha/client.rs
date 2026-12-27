//! Read-only Home Assistant transport: `GET /api/states`, and over the WebSocket API
//! only the recorder's long-term statistics. Nothing here calls a service or writes.
//!
//! The URL, the token and Home Assistant's error texts never appear in errors.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, TimeZone, Utc};
use futures_util::{SinkExt, StreamExt};
use lios_connector_sdk::{get_json, parse_rfc3339, ConnectorError, ErrorKind};
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const TIMEOUT: Duration = Duration::from_secs(30);
const STATISTICS: &str = "recorder/statistics_during_period";

/// Where one instance is and how to log in. No `Debug`: it holds the token.
#[derive(Clone)]
pub struct HaEndpoint {
    base: String,
    token: String,
}

impl HaEndpoint {
    /// `None` unless both are set.
    pub fn new(url: Option<String>, token: Option<String>) -> Option<Self> {
        Some(Self {
            base: url?.trim_end_matches('/').to_string(),
            token: token?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct EntityState {
    pub state: String,
    pub attributes: Value,
    /// Last report by the integration, else the last update.
    pub reported_at: Option<DateTime<Utc>>,
}

impl EntityState {
    pub fn text(&self, attribute: &str) -> Option<&str> {
        self.attributes.get(attribute)?.as_str()
    }
}

/// Every entity of the instance, by entity id.
pub async fn states(
    http: &reqwest::Client,
    endpoint: &HaEndpoint,
) -> Result<HashMap<String, EntityState>, ConnectorError> {
    let url = format!("{}/api/states", endpoint.base);
    let body = get_json(http, &url, "states", Some(&endpoint.token), &[])
        .await
        .map_err(|mut e| {
            if e.kind == ErrorKind::Unauthorized {
                e.kind = ErrorKind::NotConnected;
                e.message = "Home Assistant rejected the token".to_string();
            }
            e
        })?;
    let list = body
        .as_array()
        .ok_or_else(|| ConnectorError::parse("states: the answer is not a list"))?;
    Ok(list
        .iter()
        .filter_map(|entry| {
            let id = entry.get("entity_id")?.as_str()?;
            let state = EntityState {
                state: entry.get("state")?.as_str()?.to_string(),
                attributes: entry.get("attributes").cloned().unwrap_or(Value::Null),
                reported_at: ["last_reported", "last_updated"]
                    .iter()
                    .find_map(|key| entry.get(*key).and_then(parse_rfc3339)),
            };
            Some((id.to_string(), state))
        })
        .collect())
}

/// One bucket of long-term statistics. Energy comes converted to kWh.
#[derive(Debug, Clone, PartialEq)]
pub struct StatRow {
    pub start: DateTime<Utc>,
    /// How much the counter grew in this bucket.
    pub change: Option<f64>,
    /// The counter at the end of the bucket.
    pub state: Option<f64>,
}

/// An authenticated WebSocket session, used for statistics only.
pub struct StatisticsSession {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

fn failed(what: &str) -> ConnectorError {
    ConnectorError::network(format!("statistics: {what}"))
}

impl StatisticsSession {
    pub async fn open(endpoint: &HaEndpoint) -> Result<Self, ConnectorError> {
        // http -> ws, https -> wss
        let url = format!("{}/api/websocket", endpoint.base.replacen("http", "ws", 1));
        let (socket, _) = tokio::time::timeout(TIMEOUT, tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| failed("the connection timed out"))?
            .map_err(|_| failed("the WebSocket connection failed"))?;
        let mut session = Self { socket, next_id: 0 };
        if session.receive().await?["type"] != "auth_required" {
            return Err(failed("unexpected greeting"));
        }
        session
            .send(json!({ "type": "auth", "access_token": endpoint.token }))
            .await?;
        if session.receive().await?["type"] != "auth_ok" {
            return Err(ConnectorError::new(
                ErrorKind::NotConnected,
                None,
                "Home Assistant rejected the token",
            ));
        }
        Ok(session)
    }

    async fn send(&mut self, message: Value) -> Result<(), ConnectorError> {
        tokio::time::timeout(
            TIMEOUT,
            self.socket.send(Message::text(message.to_string())),
        )
        .await
        .map_err(|_| failed("sending timed out"))?
        .map_err(|_| failed("sending failed"))
    }

    async fn receive(&mut self) -> Result<Value, ConnectorError> {
        loop {
            let message = tokio::time::timeout(TIMEOUT, self.socket.next())
                .await
                .map_err(|_| failed("no answer in time"))?
                .ok_or_else(|| failed("the connection closed"))?
                .map_err(|_| failed("receiving failed"))?;
            if let Message::Text(text) = message {
                return serde_json::from_str(&text)
                    .map_err(|_| ConnectorError::parse("statistics: not valid JSON"));
            }
        }
    }

    /// The buckets of one statistic in `[from, to)`, oldest first. `period` is `hour`
    /// or `month`. Empty when the recorder keeps nothing for it.
    pub async fn statistics(
        &mut self,
        statistic_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        period: &str,
    ) -> Result<Vec<StatRow>, ConnectorError> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({
            "id": id,
            "type": STATISTICS,
            "start_time": from.to_rfc3339(),
            "end_time": to.to_rfc3339(),
            "statistic_ids": [statistic_id],
            "period": period,
            "types": ["change", "state"],
            "units": { "energy": "kWh" },
        }))
        .await?;
        let answer = loop {
            let answer = self.receive().await?;
            if answer["id"] == id {
                break answer;
            }
        };
        if answer["success"] != true {
            return Err(failed("Home Assistant refused the request"));
        }
        let rows = match answer["result"].get(statistic_id) {
            None => return Ok(Vec::new()),
            Some(rows) => rows
                .as_array()
                .ok_or_else(|| ConnectorError::parse("statistics: unexpected result"))?,
        };
        rows.iter()
            .map(|row| {
                // Milliseconds since 1970 in current releases, a timestamp in older ones.
                let start = match &row["start"] {
                    Value::Number(n) => n
                        .as_f64()
                        .and_then(|ms| Utc.timestamp_millis_opt(ms as i64).single()),
                    other => parse_rfc3339(other),
                };
                Ok(StatRow {
                    start: start
                        .ok_or_else(|| ConnectorError::parse("statistics: row without start"))?,
                    change: row["change"].as_f64(),
                    state: row["state"].as_f64(),
                })
            })
            .collect()
    }

    pub async fn close(mut self) {
        let _ = tokio::time::timeout(TIMEOUT, self.socket.close(None)).await;
    }
}
