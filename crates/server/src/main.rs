use std::sync::Arc;

use lios_server::api::{router, AppState};
use lios_server::calendar::CalendarService;
use lios_server::claude_connect::ClaudeConnectManager;
use lios_server::codex_connect::CodexConnectManager;
use lios_server::config::Config;
use lios_server::connectors::{Registry, CONNECTORS};
use lios_server::documents::DocumentService;
use lios_server::home::HomeService;
use lios_server::infra::InfraService;
use lios_server::litellm_pricing::LiteLlmPricing;
use lios_server::litellm_spend::{parse_spend_keys, LiteLlmSpend};
use lios_server::mail::MailService;
use lios_server::news::NewsService;
use lios_server::scheduler;
use lios_server::store::Store;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let parsed = match Config::from_env() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("lios-server: configuration error: {e}");
            std::process::exit(2);
        }
    };
    let config = parsed.config;

    if let Some(parent) = std::path::Path::new(&config.db_path).parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!("lios-server: cannot create data directory: {e}");
                std::process::exit(2);
            }
        }
    }
    let store = match Store::open(&config.db_path) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("lios-server: cannot open database {}: {e}", config.db_path);
            std::process::exit(2);
        }
    };

    let defaults = config.connectors.clone();
    let registry = match Registry::load(&config.settings_path, config.connectors) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            eprintln!("lios-server: {e}");
            std::process::exit(2);
        }
    };
    for connector in &CONNECTORS {
        if !registry.is_enabled(connector.id) {
            info!("{} connector is turned off in the app", connector.name);
            continue;
        }
        match registry.build(connector.id).map(|c| c.connection()) {
            Some(status) if !status.is_ready() => warn!(
                "{} connector not connected: {}",
                connector.name,
                status.detail.unwrap_or_default()
            ),
            _ => {}
        }
    }
    let http = match reqwest::Client::builder()
        .user_agent("lios-server/0.1")
        .timeout(scheduler::FETCH_TIMEOUT)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("lios-server: cannot build HTTP client: {e}");
            std::process::exit(2);
        }
    };

    let codex_connect = Arc::new(CodexConnectManager::new(
        defaults.codex_store.clone(),
        defaults.codex_endpoints.clone(),
    ));

    let claude_connect = Arc::new(ClaudeConnectManager::new(defaults.claude.cli()));

    tokio::spawn(scheduler::run_loop(
        store.clone(),
        registry.clone(),
        http.clone(),
        config.snapshot_interval,
    ));

    let mail_settings = registry.mail();
    if !mail_settings.accounts.is_empty() {
        if mail_settings.endpoint.is_none() {
            warn!("Mail not connected: the mail server URL or token is not set");
        }
        if mail_settings.classifier.is_none() {
            warn!("Mail stays unclassified: LITELLM_BASE_URL or the model key is not set");
        }
    }
    let mail = Arc::new(MailService::new(
        registry.clone(),
        store.clone(),
        http.clone(),
    ));
    tokio::spawn(mail.clone().run_loop(config.snapshot_interval));

    let home = Arc::new(HomeService::new(
        registry.clone(),
        store.clone(),
        http.clone(),
        config.tz,
        config.ha_sensor_stale,
    ));
    tokio::spawn(home.clone().run_loop(config.snapshot_interval));

    let news_settings = registry.news();
    if !news_settings.prompt.is_empty() && news_settings.ranker.is_none() {
        warn!("News stays unranked: LITELLM_BASE_URL or the model key is not set");
    }
    let news = Arc::new(NewsService::new(
        registry.clone(),
        store.clone(),
        http.clone(),
    ));
    tokio::spawn(news.clone().run_loop(config.snapshot_interval));

    let documents = registry.documents();
    if documents.endpoint.is_some() && !documents.prompt.is_empty() && documents.judge.is_none() {
        warn!("Documents stay unclassified: LITELLM_BASE_URL or the model key is not set");
    }
    let documents = Arc::new(DocumentService::new(
        registry.clone(),
        store.clone(),
        http.clone(),
        config.tz,
    ));
    tokio::spawn(documents.clone().run_loop(config.snapshot_interval));

    let calendar = match CalendarService::new(registry.clone(), store.clone(), config.tz) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("lios-server: cannot build HTTP client: {e}");
            std::process::exit(2);
        }
    };
    tokio::spawn(calendar.clone().run_loop(config.snapshot_interval));

    let infra = Arc::new(InfraService::new(
        registry.clone(),
        store.clone(),
        config.tz,
    ));
    infra.spawn(config.snapshot_interval);

    let litellm_pricing = config.litellm_pricing_key.and_then(|key| {
        let Some(base_url) = defaults.litellm_base_url.as_deref() else {
            warn!(
                "T3 and Hermes usage of LiteLLM models stays unpriced: LITELLM_BASE_URL is not set"
            );
            return None;
        };
        match LiteLlmPricing::new(base_url, key) {
            Ok(pricing) => Some(pricing),
            Err(e) => {
                warn!(
                    "T3 and Hermes usage of LiteLLM models stays unpriced: {}",
                    e.without_url()
                );
                None
            }
        }
    });

    // Spend prices only what the rates cannot, so it needs the pricing set up as well.
    let litellm_spend = config.litellm_spend_keys.and_then(|raw| {
        let off = |why: &str| {
            warn!("LiteLLM spend is not used: {why}");
            None
        };
        let keys = match parse_spend_keys(&raw) {
            Ok(keys) if keys.is_empty() => return None,
            Ok(keys) => keys,
            Err(e) => return off(&format!("LIOS_LITELLM_SPEND_KEYS {e}")),
        };
        if litellm_pricing.is_none() {
            return off("it needs LIOS_LITELLM_PRICING_KEY and LITELLM_BASE_URL");
        }
        let (Some(base_url), Some(key)) = (
            defaults.litellm_base_url.as_deref(),
            defaults.litellm_api_key.clone(),
        ) else {
            return off("LITELLM_BASE_URL or LITELLM_API_KEY is not set");
        };
        match LiteLlmSpend::new(base_url, key, keys) {
            Ok(spend) => Some(spend),
            Err(e) => off(&e.without_url().to_string()),
        }
    });
    let litellm_pricing = litellm_pricing.map(|pricing| pricing.with_spend(litellm_spend));

    let state = AppState::new(store, config.app_token, config.stale_after, config.tz)
        .with_t3_upload_token(config.t3_upload_token)
        .with_hermes_upload_token(config.hermes_upload_token)
        .with_litellm_pricing(litellm_pricing)
        .with_codex_connect(codex_connect, http)
        .with_claude(claude_connect, Arc::new(defaults.claude.clone()))
        .with_registry(registry)
        .with_mail(mail)
        .with_home(home)
        .with_news(news)
        .with_documents(documents)
        .with_calendar(calendar)
        .with_infra(infra);
    let app = router(state);
    let listener = match tokio::net::TcpListener::bind(&config.bind).await {
        Ok(l) => l,
        Err(e) => {
            error!("cannot bind {}: {e}", config.bind);
            std::process::exit(2);
        }
    };
    info!(
        "lios-server listening on {} (snapshot every {}s, stale after {}s, tz {})",
        config.bind,
        config.snapshot_interval.as_secs(),
        config.stale_after.as_secs(),
        config.tz
    );

    let shutdown = async {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        #[cfg(unix)]
        let terminate = async {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        tokio::select! {
            _ = ctrl_c => {},
            _ = terminate => {},
        }
        info!("shutting down");
    };

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
    {
        error!("server error: {e}");
        std::process::exit(1);
    }
}
