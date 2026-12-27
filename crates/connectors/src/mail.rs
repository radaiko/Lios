//! Mail through an `mcp-email-server` MCP endpoint.
//!
//! Exactly four tools are used: `list_available_accounts`, `list_emails_metadata`,
//! `get_emails_content` and `mark_emails_as_read`. Nothing here sends, moves, deletes or
//! drafts mail, and there is no way to call another tool from outside this crate. This
//! restriction is ours: the server does not scope its tokens.

use std::collections::HashMap;

use chrono::{DateTime, SecondsFormat, Utc};
use lios_connector_sdk::{ConnectorError, ErrorKind};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp::McpSession;

/// Largest page and largest mark-read batch the server accepts.
pub const PAGE_SIZE: u64 = 100;
pub const MARK_BATCH: usize = 100;

/// Where the mail MCP server is. `Debug` is deliberately not implemented.
#[derive(Clone)]
pub struct MailEndpoint {
    url: String,
    token: String,
}

impl MailEndpoint {
    /// `None` unless both values are set. A URL without a path gets `/mcp`.
    pub fn new(url: Option<String>, token: Option<String>) -> Option<Self> {
        let url = url?.trim().trim_end_matches('/').to_string();
        let token = token?.trim().to_string();
        if url.is_empty() || token.is_empty() {
            return None;
        }
        let after_scheme = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
        let url = if after_scheme.contains('/') {
            url
        } else {
            format!("{url}/mcp")
        };
        Some(Self { url, token })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MailAccount {
    pub account_name: String,
    pub can_receive: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MailHeader {
    pub email_id: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub sender: String,
    /// The message's `Date` header, set by the sender. `since`/`before` filter on the
    /// provider's INTERNALDATE, which is not returned.
    pub date: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MailPage {
    pub emails: Vec<MailHeader>,
    /// Matches over all pages.
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkResult {
    Succeeded,
    Failed,
    Unknown,
}

pub struct MailSession(McpSession);

impl MailSession {
    pub async fn open(
        http: &reqwest::Client,
        endpoint: &MailEndpoint,
    ) -> Result<Self, ConnectorError> {
        McpSession::open(http, &endpoint.url, &endpoint.token)
            .await
            .map(Self)
    }

    pub async fn close(self) {
        self.0.close().await;
    }

    pub async fn accounts(&mut self) -> Result<Vec<MailAccount>, ConnectorError> {
        let value = self
            .0
            .call_tool("list_available_accounts", json!({}))
            .await?;
        // A list result is wrapped as {"result": [...]} in structured content.
        parse(
            "list_available_accounts",
            value.get("result").unwrap_or(&value).clone(),
        )
    }

    /// One page of INBOX metadata in `[since, before)`.
    pub async fn list(
        &mut self,
        account: &str,
        since: DateTime<Utc>,
        before: DateTime<Utc>,
        page: u64,
    ) -> Result<MailPage, ConnectorError> {
        let value = self
            .0
            .call_tool(
                "list_emails_metadata",
                json!({
                    "account_name": account,
                    "page": page,
                    "page_size": PAGE_SIZE,
                    "since": since.to_rfc3339_opts(SecondsFormat::Micros, true),
                    "before": before.to_rfc3339_opts(SecondsFormat::Micros, true),
                }),
            )
            .await?;
        parse("list_emails_metadata", value)
    }

    /// Plain-text bodies by id, cut to `max_chars`. Ids the server could not read are
    /// absent. Never marks anything as read.
    pub async fn bodies(
        &mut self,
        account: &str,
        ids: &[String],
        max_chars: usize,
    ) -> Result<HashMap<String, String>, ConnectorError> {
        #[derive(Deserialize)]
        struct Content {
            emails: Vec<Body>,
        }
        #[derive(Deserialize)]
        struct Body {
            email_id: String,
            #[serde(default)]
            body: String,
        }
        let value = self
            .0
            .call_tool(
                "get_emails_content",
                json!({
                    "account_name": account,
                    "email_ids": ids,
                    "max_body_length": max_chars,
                    "include_headers": [],
                }),
            )
            .await?;
        let content: Content = parse("get_emails_content", value)?;
        Ok(content
            .emails
            .into_iter()
            .map(|e| {
                let body = e.body.strip_suffix("...[TRUNCATED]").unwrap_or(&e.body);
                (e.email_id, body.to_string())
            })
            .collect())
    }

    /// Mark at most [`MARK_BATCH`] INBOX mails as read; one result per requested id.
    pub async fn mark_read(
        &mut self,
        account: &str,
        ids: &[String],
    ) -> Result<Vec<(String, MarkResult)>, ConnectorError> {
        if ids.is_empty() || ids.len() > MARK_BATCH {
            return Err(ConnectorError::new(
                ErrorKind::Parse,
                None,
                "mark_emails_as_read: batch must have 1 to 100 ids",
            ));
        }
        let value = self
            .0
            .call_tool(
                "mark_emails_as_read",
                json!({ "account_name": account, "email_ids": ids, "mailbox": "INBOX" }),
            )
            .await?;
        let text = value
            .get("result")
            .unwrap_or(&value)
            .as_str()
            .ok_or_else(|| ConnectorError::parse("mark_emails_as_read: result is not text"))?;
        parse_mark_result(text, ids)
    }
}

fn parse<T: serde::de::DeserializeOwned>(tool: &str, value: Value) -> Result<T, ConnectorError> {
    // serde's message can quote values from the response, so it is dropped.
    serde_json::from_value(value)
        .map_err(|_| ConnectorError::parse(format!("{tool}: unexpected result shape")))
}

/// The server answers in text: `Successfully marked N email(s) as read`, or
/// `Mark-read result [succeeded: 1, 2; failed: 3; unknown: 4 (detail); warning: ...]`.
/// An id that is not listed is unknown.
fn parse_mark_result(
    text: &str,
    ids: &[String],
) -> Result<Vec<(String, MarkResult)>, ConnectorError> {
    let unreadable = || ConnectorError::parse("mark_emails_as_read: unreadable result");
    if let Some(rest) = text.strip_prefix("Successfully marked ") {
        let count: usize = rest
            .split_whitespace()
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(unreadable)?;
        if count != ids.len() {
            return Err(unreadable());
        }
        return Ok(ids
            .iter()
            .map(|id| (id.clone(), MarkResult::Succeeded))
            .collect());
    }
    let sections = text
        .strip_prefix("Mark-read result [")
        .and_then(|t| t.strip_suffix(']'))
        .ok_or_else(unreadable)?;
    let mut found: HashMap<&str, MarkResult> = HashMap::new();
    for section in sections.split("; ") {
        let Some((status, targets)) = section.split_once(": ") else {
            continue;
        };
        let status = match status {
            "succeeded" => MarkResult::Succeeded,
            "failed" => MarkResult::Failed,
            "unknown" => MarkResult::Unknown,
            _ => continue,
        };
        for target in targets.split(", ") {
            if let Some(id) = target.split_whitespace().next() {
                found.insert(id, status);
            }
        }
    }
    Ok(ids
        .iter()
        .map(|id| {
            let result = found.get(id.as_str()).copied();
            (id.clone(), result.unwrap_or(MarkResult::Unknown))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_per_id_mark_results() {
        use MarkResult::{Failed, Succeeded, Unknown};
        let all = parse_mark_result("Successfully marked 2 email(s) as read", &ids(&["1", "2"]));
        assert_eq!(
            all.unwrap(),
            vec![("1".into(), Succeeded), ("2".into(), Succeeded)]
        );
        let mixed = parse_mark_result(
            "Mark-read result [succeeded: 1, 2; failed: 3; unknown: 4 (store-unknown); warning: reconciliation needed]",
            &ids(&["1", "2", "3", "4", "5"]),
        )
        .unwrap();
        let states: Vec<MarkResult> = mixed.into_iter().map(|(_, r)| r).collect();
        assert_eq!(states, [Succeeded, Succeeded, Failed, Unknown, Unknown]);
        assert!(parse_mark_result("done", &ids(&["1"])).is_err());
        assert!(
            parse_mark_result("Successfully marked 1 email(s) as read", &ids(&["1", "2"])).is_err()
        );
    }

    #[test]
    fn endpoint_needs_url_and_token_and_defaults_the_path() {
        assert!(MailEndpoint::new(Some("http://mail.test".into()), None).is_none());
        let bare = MailEndpoint::new(Some("http://mail.test:8000/".into()), Some("t".into()));
        assert_eq!(bare.unwrap().url, "http://mail.test:8000/mcp");
        let full = MailEndpoint::new(Some("http://mail.test/x/mcp".into()), Some("t".into()));
        assert_eq!(full.unwrap().url, "http://mail.test/x/mcp");
    }
}
