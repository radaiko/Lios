//! Minimal MCP client: JSON-RPC 2.0 over Streamable HTTP.
//!
//! Only what the mail and documents connectors need: `initialize`, tool calls with the
//! `Mcp-Session-Id` header, and `DELETE` to end the session. A response body may be
//! plain JSON or SSE (`data:` lines).
//!
//! The server URL, the token and the server's error texts never appear in errors: tool
//! errors can quote addresses or subjects.

use std::time::Duration;

use lios_connector_sdk::{ConnectorError, ErrorKind};
use serde_json::{json, Value};

const PROTOCOL_VERSION: &str = "2025-03-26";
const SESSION_HEADER: &str = "Mcp-Session-Id";
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// An initialized MCP session. Call [`McpSession::close`] when done: a stateful server
/// keeps resources per session.
pub struct McpSession {
    http: reqwest::Client,
    url: String,
    token: String,
    session_id: Option<String>,
    next_id: u64,
}

impl McpSession {
    pub async fn open(
        http: &reqwest::Client,
        url: &str,
        token: &str,
    ) -> Result<Self, ConnectorError> {
        let mut session = Self {
            http: http.clone(),
            url: url.to_string(),
            token: token.to_string(),
            session_id: None,
            next_id: 0,
        };
        session
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "lios", "version": env!("CARGO_PKG_VERSION") },
                }),
                "initialize",
            )
            .await?;
        session
            .send(
                &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
                "initialize",
            )
            .await?;
        Ok(session)
    }

    /// Call a tool and return its structured result. Crate-private on purpose: which
    /// tools may be called is decided by the connector modules, not by the server core.
    pub(crate) async fn call_tool(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<Value, ConnectorError> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                name,
            )
            .await?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            // Some servers report their backend's rejected login only inside the text.
            // Nothing but that status code is taken from it.
            if let Some(status @ (401 | 403)) = tool_error_status(&result) {
                return Err(ConnectorError::http(status, name));
            }
            return Err(ConnectorError::new(
                ErrorKind::Http,
                None,
                format!("{name}: the server reported a tool error"),
            ));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .and_then(|text| serde_json::from_str(text).ok())
            .ok_or_else(|| ConnectorError::parse(format!("{name}: result has no readable content")))
    }

    /// Ask the server to end the session. Best effort.
    pub async fn close(self) {
        let Some(id) = &self.session_id else {
            return;
        };
        let _ = self
            .http
            .delete(&self.url)
            .bearer_auth(&self.token)
            .header(SESSION_HEADER, id)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
    }

    async fn send(&mut self, body: &Value, context: &str) -> Result<String, ConnectorError> {
        let mut request = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .timeout(REQUEST_TIMEOUT)
            .json(body);
        if let Some(id) = &self.session_id {
            request = request.header(SESSION_HEADER, id);
        }
        let response = request.send().await.map_err(|e| network(context, &e))?;
        if !response.status().is_success() {
            return Err(ConnectorError::http(response.status().as_u16(), context));
        }
        if let Some(id) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
        {
            self.session_id = Some(id.to_string());
        }
        response.text().await.map_err(|e| network(context, &e))
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        context: &str,
    ) -> Result<Value, ConnectorError> {
        self.next_id += 1;
        let id = self.next_id;
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let text = self.send(&body, context).await?;
        let mut message = response_message(&text, id)
            .ok_or_else(|| ConnectorError::parse(format!("{context}: no JSON-RPC response")))?;
        if message.get("error").is_some() {
            return Err(ConnectorError::new(
                ErrorKind::Http,
                None,
                format!("{context}: JSON-RPC error"),
            ));
        }
        message
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| ConnectorError::parse(format!("{context}: response has no result")))
    }
}

/// The `status` number of a JSON error text, after any prefix the server puts before it.
fn tool_error_status(result: &Value) -> Option<u16> {
    let text = result.pointer("/content/0/text")?.as_str()?;
    let json: Value = serde_json::from_str(&text[text.find('{')?..]).ok()?;
    u16::try_from(json.get("status")?.as_u64()?).ok()
}

/// A URL without a path gets `/mcp`.
pub(crate) fn endpoint_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    if after_scheme.contains('/') {
        url.to_string()
    } else {
        format!("{url}/mcp")
    }
}

fn network(context: &str, error: &reqwest::Error) -> ConnectorError {
    let class = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "could not connect"
    } else {
        "request failed"
    };
    ConnectorError::network(format!("{context}: {class}"))
}

/// The JSON-RPC response with `id` from a plain JSON or SSE body.
fn response_message(body: &str, id: u64) -> Option<Value> {
    let matches = |v: &Value| v.get("id").and_then(Value::as_u64) == Some(id);
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        return matches(&value).then_some(value);
    }
    let normalized = body.replace("\r\n", "\n");
    normalized.split("\n\n").find_map(|event| {
        let data: Vec<&str> = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|d| d.strip_prefix(' ').unwrap_or(d))
            .collect();
        serde_json::from_str::<Value>(&data.join("\n"))
            .ok()
            .filter(matches)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_plain_json_and_sse_bodies() {
        let plain = r#"{"jsonrpc":"2.0","id":2,"result":{}}"#;
        assert!(response_message(plain, 2).is_some());
        assert!(response_message(plain, 3).is_none());
        let sse = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\r\n\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"a\":1}}\r\n\r\n";
        assert_eq!(response_message(sse, 2).unwrap()["result"]["a"], 1);
        assert!(response_message("<html>", 2).is_none());
    }
}
