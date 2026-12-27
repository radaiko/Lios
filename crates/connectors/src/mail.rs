//! Mail through an `mcp-email-server` MCP endpoint.
//!
//! Exactly these tools are used: `list_available_accounts`, `list_emails_metadata`,
//! `get_emails_content`, `mark_emails_as_read`, `archive_emails`, and for deleting
//! `list_mailboxes` with `move_emails` into the Trash. Nothing here sends, drafts or
//! permanently deletes mail, and there is no way to call another tool from outside this
//! crate. This restriction is ours: the server does not scope its tokens.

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
        outcomes(
            "mark_emails_as_read",
            &value,
            ids,
            ("Successfully marked ", "Mark-read result ["),
        )
    }

    /// Move at most [`MARK_BATCH`] INBOX mails to the account's Archive folder.
    pub async fn archive(
        &mut self,
        account: &str,
        ids: &[String],
    ) -> Result<Vec<(String, MarkResult)>, ConnectorError> {
        let value = self
            .0
            .call_tool(
                "archive_emails",
                json!({ "account_name": account, "email_ids": ids, "mailbox": "INBOX" }),
            )
            .await?;
        outcomes(
            "archive_emails",
            &value,
            ids,
            ("Successfully archived ", "Archive result ["),
        )
    }

    /// Move at most [`MARK_BATCH`] INBOX mails to the Trash folder, from where the owner
    /// can still get them back.
    pub async fn trash(
        &mut self,
        account: &str,
        ids: &[String],
    ) -> Result<Vec<(String, MarkResult)>, ConnectorError> {
        #[derive(Deserialize)]
        struct Mailbox {
            name: String,
            #[serde(default)]
            flags: Vec<String>,
        }
        let value = self
            .0
            .call_tool("list_mailboxes", json!({ "account_name": account }))
            .await?;
        let mailboxes: Vec<Mailbox> = parse(
            "list_mailboxes",
            value.get("result").unwrap_or(&value).clone(),
        )?;
        let flagged = mailboxes
            .iter()
            .find(|m| m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Trash")));
        let named = || {
            TRASH_NAMES
                .iter()
                .find_map(|name| mailboxes.iter().find(|m| m.name.eq_ignore_ascii_case(name)))
        };
        let folder = flagged.or_else(named).ok_or_else(|| {
            ConnectorError::new(ErrorKind::Io, None, "the account has no Trash folder")
        })?;
        let value = self
            .0
            .call_tool(
                "move_emails",
                json!({
                    "account_name": account,
                    "email_ids": ids,
                    "source_mailbox": "INBOX",
                    "destination_mailbox": folder.name,
                }),
            )
            .await?;
        outcomes(
            "move_emails",
            &value,
            ids,
            ("Successfully moved ", "Move result ["),
        )
    }
}

/// Used when the server flags no mailbox as Trash.
const TRASH_NAMES: [&str; 6] = [
    "Trash",
    "Deleted Items",
    "Deleted Messages",
    "[Gmail]/Trash",
    "[Google Mail]/Trash",
    "INBOX.Trash",
];

/// The per-id results in a mutation tool's text answer.
fn outcomes(
    tool: &str,
    value: &Value,
    ids: &[String],
    prefixes: (&str, &str),
) -> Result<Vec<(String, MarkResult)>, ConnectorError> {
    let text = value
        .get("result")
        .unwrap_or(value)
        .as_str()
        .ok_or_else(|| ConnectorError::parse(format!("{tool}: result is not text")))?;
    parse_outcomes(text, ids, prefixes)
        .ok_or_else(|| ConnectorError::parse(format!("{tool}: unreadable result")))
}

fn parse<T: serde::de::DeserializeOwned>(tool: &str, value: Value) -> Result<T, ConnectorError> {
    // serde's message can quote values from the response, so it is dropped.
    serde_json::from_value(value)
        .map_err(|_| ConnectorError::parse(format!("{tool}: unexpected result shape")))
}

/// The server answers in text: `Successfully marked N email(s) as read`, or
/// `Mark-read result [succeeded: 1, 2; failed: 3; unknown: 4 (detail); warning: ...]`,
/// and likewise for moving and archiving. An id that is not listed is unknown.
fn parse_outcomes(
    text: &str,
    ids: &[String],
    (success, partial): (&str, &str),
) -> Option<Vec<(String, MarkResult)>> {
    if let Some(rest) = text.strip_prefix(success) {
        let count: usize = rest.split_whitespace().next()?.parse().ok()?;
        return (count == ids.len()).then(|| {
            ids.iter()
                .map(|id| (id.clone(), MarkResult::Succeeded))
                .collect()
        });
    }
    let sections = text.strip_prefix(partial)?.strip_suffix(']')?;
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
    Some(
        ids.iter()
            .map(|id| {
                let result = found.get(id.as_str()).copied();
                (id.clone(), result.unwrap_or(MarkResult::Unknown))
            })
            .collect(),
    )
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
        let parse_mark_result = |text, ids: &[String]| {
            parse_outcomes(text, ids, ("Successfully marked ", "Mark-read result ["))
        };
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
        assert!(parse_mark_result("done", &ids(&["1"])).is_none());
        assert!(
            parse_mark_result("Successfully marked 1 email(s) as read", &ids(&["1", "2"]))
                .is_none()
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
