//! Lios server core: append-only snapshot history, scheduler and the app API.

pub mod api;
pub mod calendar;
pub mod calendar_api;
pub mod calendar_store;
pub mod claude_connect;
pub mod codex_connect;
pub mod config;
pub mod connectors;
pub mod health;
pub mod health_insights;
pub mod home;
pub mod home_api;
pub mod home_store;
pub mod mail;
pub mod mail_api;
pub mod mail_classify;
pub mod mail_store;
pub mod news;
pub mod news_api;
pub mod news_rank;
pub mod news_store;
pub mod overview;
pub mod scheduler;
pub mod store;
