//! First-party connectors for Lios.

pub mod caldav;
pub mod calendar;
pub mod claude;
pub mod codex;
pub mod ha;
pub mod infra;
pub mod litellm_codex;
pub mod mail;
pub mod mcp;
pub mod news;
pub mod openrouter;
pub mod paperless;

pub use claude::{ClaudeCli, ClaudeConnector};
pub use codex::{CodexAuthStore, CodexConnector, CodexEndpoints, CodexTokens};
pub use litellm_codex::LiteLlmCodexConnector;
pub use mail::{MailAccount, MailEndpoint, MailHeader, MailSession, MarkResult};
pub use openrouter::OpenRouterConnector;
