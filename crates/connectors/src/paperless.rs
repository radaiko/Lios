//! Documents from Paperless-ngx through a `paperless-mcp` MCP endpoint.
//!
//! Lios is read-only for documents. Exactly two tools are used, `list_documents` and
//! `get_document_content`, and there is no way to call another one from outside this
//! crate. The server also offers tools that upload, change and delete.
//!
//! `list_documents` has no filter for the time a document was added (the server drops
//! arguments it does not know), so callers page through it newest first. It already
//! resolves the names of correspondent, document type and tags.

use chrono::{DateTime, Utc};
use lios_connector_sdk::ConnectorError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp::{endpoint_url, McpSession};

pub const PAGE_SIZE: u64 = 100;
const ORDERING: &str = "-added";

/// Where the Paperless MCP server is. `Debug` is deliberately not implemented.
#[derive(Clone)]
pub struct PaperlessEndpoint {
    url: String,
    token: String,
}

impl PaperlessEndpoint {
    /// `None` unless both values are set. A URL without a path gets `/mcp`.
    pub fn new(url: Option<String>, token: Option<String>) -> Option<Self> {
        let url = url?.trim().to_string();
        let token = token?.trim().to_string();
        if url.is_empty() || token.is_empty() {
            return None;
        }
        Some(Self {
            url: endpoint_url(&url),
            token,
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub id: i64,
    pub title: String,
    pub correspondent: Option<String>,
    pub document_type: Option<String>,
    pub tags: Vec<String>,
    /// The date on the document, `YYYY-MM-DD`.
    pub created: Option<String>,
    /// When Paperless took it in.
    pub added: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct DocumentPage {
    /// Newest added first.
    pub documents: Vec<Document>,
    pub has_next: bool,
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct RawDocument {
    id: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    correspondent: Option<Named>,
    #[serde(default)]
    document_type: Option<Named>,
    #[serde(default)]
    tags: Vec<Named>,
    #[serde(default)]
    created: Option<String>,
    added: DateTime<Utc>,
}

#[derive(Deserialize)]
struct RawPage {
    next: Option<String>,
    results: Vec<RawDocument>,
}

#[derive(Deserialize)]
struct RawContent {
    content: Option<String>,
}

pub struct PaperlessSession(McpSession);

impl PaperlessSession {
    pub async fn open(
        http: &reqwest::Client,
        endpoint: &PaperlessEndpoint,
    ) -> Result<Self, ConnectorError> {
        McpSession::open(http, &endpoint.url, &endpoint.token)
            .await
            .map(Self)
    }

    pub async fn close(self) {
        self.0.close().await;
    }

    /// One page of all documents, newest added first. Pages count from 1.
    pub async fn documents(&mut self, page: u64) -> Result<DocumentPage, ConnectorError> {
        let value = self
            .0
            .call_tool(
                "list_documents",
                json!({ "page": page, "page_size": PAGE_SIZE, "ordering": ORDERING }),
            )
            .await?;
        let raw: RawPage = parse("list_documents", value)?;
        let documents = raw
            .results
            .into_iter()
            .map(|d| Document {
                id: d.id,
                title: d.title.unwrap_or_default(),
                correspondent: d.correspondent.map(|n| n.name),
                document_type: d.document_type.map(|n| n.name),
                tags: d.tags.into_iter().map(|n| n.name).collect(),
                // Older API versions send a date and time.
                created: d.created.map(|c| c.chars().take(10).collect()),
                added: d.added,
            })
            .collect();
        Ok(DocumentPage {
            documents,
            has_next: raw.next.is_some(),
        })
    }

    /// The recognized text of a document; empty when there is none.
    pub async fn content(&mut self, id: i64) -> Result<String, ConnectorError> {
        let value = self
            .0
            .call_tool("get_document_content", json!({ "id": id }))
            .await?;
        let raw: RawContent = parse("get_document_content", value)?;
        Ok(raw.content.unwrap_or_default())
    }
}

fn parse<T: serde::de::DeserializeOwned>(tool: &str, value: Value) -> Result<T, ConnectorError> {
    // serde's message can quote values from the response, so it is dropped.
    serde_json::from_value(value)
        .map_err(|_| ConnectorError::parse(format!("{tool}: unexpected result shape")))
}
