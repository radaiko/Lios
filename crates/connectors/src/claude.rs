//! Claude subscription usage, through the unmodified Claude Code CLI.
//!
//! Lios never reads, stores or refreshes Claude tokens: Claude Code signs in through
//! Anthropic's own flow and keeps its login in its own config directory. Lios only runs
//!   `claude auth login --claudeai`  (prints a sign-in URL, reads the pasted code)
//!   `claude auth status`            (JSON with `loggedIn`)
//!   `claude -p /usage`              (local command, no model request)
//!
//! `/usage` is human-readable text, so a Claude Code update can change it. Lines read:
//!   `Current session: 2% used · ... · resets Dec 27 at 8:20pm (UTC)`
//!   `Current week (all models): 3% used · ... · resets Jan 2, 2027 at 10pm (UTC)`
//! A response without any such line is a parse error, never 0%.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use lios_connector_sdk::{
    ConnectionStatus, Connector, ConnectorError, ErrorKind, ProviderValues, UsageWindow,
    WindowScope,
};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub const DEFAULT_BIN: &str = "claude";
const LOGIN_URL_TIMEOUT: Duration = Duration::from_secs(20);
const LOGIN_CODE_TIMEOUT: Duration = Duration::from_secs(45);
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// How to run Claude Code: the binary and the directory holding its own login.
#[derive(Debug, Clone)]
pub struct ClaudeCli {
    bin: PathBuf,
    config_dir: PathBuf,
}

/// A running `claude auth login` that is waiting for the code from the browser.
pub struct ClaudeLogin {
    pub url: String,
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl ClaudeCli {
    pub fn new(bin: impl Into<PathBuf>, config_dir: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            config_dir: config_dir.into(),
        }
    }

    /// Whether the binary exists (a bare name is looked up in `PATH`).
    pub fn is_installed(&self) -> bool {
        if self.bin.components().count() > 1 {
            return self.bin.is_file();
        }
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(&self.bin).is_file()))
    }

    /// A command with a clean environment: the server's own secrets are not passed on.
    fn command(&self, args: &[&str]) -> Result<Command, ConnectorError> {
        std::fs::create_dir_all(&self.config_dir).map_err(|e| {
            ConnectorError::new(
                ErrorKind::Io,
                None,
                format!("Claude config directory could not be created: {e}"),
            )
        })?;
        let mut command = Command::new(&self.bin);
        command
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.config_dir)
            .env("CLAUDE_CONFIG_DIR", &self.config_dir)
            // Reset times are printed in this zone.
            .env("TZ", "UTC")
            // There is no browser here; the URL is opened on the phone.
            .env("BROWSER", "true")
            .env("DISABLE_AUTOUPDATER", "1")
            .current_dir(&self.config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        Ok(command)
    }

    /// Run to completion and read the JSON it prints (also on a non-zero exit).
    async fn json(&self, args: &[&str], context: &str) -> Result<Value, ConnectorError> {
        let output = self
            .command(args)?
            .output()
            .await
            .map_err(|e| start_error(context, e))?;
        serde_json::from_slice(&output.stdout)
            .map_err(|_| ConnectorError::parse(format!("{context}: output is not valid JSON")))
    }

    /// Whether Claude Code holds a login; `None` when it cannot be asked.
    pub async fn logged_in(&self) -> Option<bool> {
        let status = self.json(&["auth", "status"], "Claude status");
        let status = tokio::time::timeout(STATUS_TIMEOUT, status).await.ok()?;
        status.ok()?.get("loggedIn")?.as_bool()
    }

    /// Sign Claude Code out, removing its stored login.
    pub async fn logout(&self) -> Result<(), ConnectorError> {
        let context = "Claude logout";
        let mut command = self.command(&["auth", "logout"])?;
        match tokio::time::timeout(STATUS_TIMEOUT, command.output()).await {
            Ok(Ok(output)) if output.status.success() => Ok(()),
            Ok(Err(e)) => Err(start_error(context, e)),
            _ => Err(ConnectorError::new(
                ErrorKind::Io,
                None,
                "Claude logout: Claude Code did not sign out",
            )),
        }
    }

    /// Start a subscription login and return once the sign-in URL is known.
    pub async fn start_login(&self) -> Result<ClaudeLogin, ConnectorError> {
        let context = "Claude login";
        let mut child = self
            .command(&["auth", "login", "--claudeai"])?
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| start_error(context, e))?;
        let (Some(stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(ConnectorError::parse(
                "Claude login: no pipes to Claude Code",
            ));
        };
        let url = tokio::time::timeout(LOGIN_URL_TIMEOUT, read_login_url(&mut stdout))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| ConnectorError::parse("Claude login: no sign-in URL was printed"))?;
        Ok(ClaudeLogin {
            url,
            child,
            stdin,
            stdout,
        })
    }
}

impl ClaudeLogin {
    /// Hand the pasted code to Claude Code and wait for it to finish signing in.
    pub async fn submit(mut self, code: &str) -> Result<(), ConnectorError> {
        let rejected = || {
            ConnectorError::new(
                ErrorKind::NotConnected,
                None,
                "Claude did not accept the code; start the connection again",
            )
        };
        self.stdin
            .write_all(format!("{code}\n").as_bytes())
            .await
            .map_err(|_| rejected())?;
        let finished = async {
            let mut rest = Vec::new();
            // Drain the output so the process is never blocked on a full pipe.
            let _ = self.stdout.read_to_end(&mut rest).await;
            self.child.wait().await
        };
        match tokio::time::timeout(LOGIN_CODE_TIMEOUT, finished).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            _ => Err(rejected()),
        }
    }
}

fn start_error(context: &str, err: std::io::Error) -> ConnectorError {
    ConnectorError::new(
        ErrorKind::Io,
        None,
        format!("{context}: Claude Code could not be started ({err})"),
    )
}

/// The URL is complete once the prompt after it has been printed.
async fn read_login_url(stdout: &mut ChildStdout) -> Option<String> {
    let mut seen = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let n = stdout.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        seen.extend_from_slice(&buffer[..n]);
        let text = String::from_utf8_lossy(&seen);
        if text.contains("Paste code here") {
            return text
                .split_whitespace()
                .find(|word| word.starts_with("https://"))
                .map(str::to_string);
        }
    }
}

#[derive(Clone)]
pub struct ClaudeConnector {
    cli: ClaudeCli,
}

impl ClaudeConnector {
    pub fn new(cli: ClaudeCli) -> Self {
        Self { cli }
    }

    pub fn cli(&self) -> ClaudeCli {
        self.cli.clone()
    }
}

#[async_trait::async_trait]
impl Connector for ClaudeConnector {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn provider(&self) -> &'static str {
        "claude"
    }

    fn connection(&self) -> ConnectionStatus {
        if self.cli.is_installed() {
            ConnectionStatus::ready()
        } else {
            ConnectionStatus::not_connected("Claude Code is not installed on the server")
        }
    }

    async fn fetch(
        &self,
        _http: &reqwest::Client,
        now: DateTime<Utc>,
    ) -> Result<ProviderValues, ConnectorError> {
        let status = self.cli.json(&["auth", "status"], "Claude status").await?;
        if status.get("loggedIn").and_then(Value::as_bool) != Some(true) {
            return Err(ConnectorError::new(
                ErrorKind::NotConnected,
                None,
                "Claude is not connected",
            ));
        }
        let usage = self
            .cli
            .json(
                &[
                    "-p",
                    "/usage",
                    "--no-session-persistence",
                    "--output-format",
                    "json",
                ],
                "Claude /usage",
            )
            .await?;
        if usage.get("is_error").and_then(Value::as_bool) != Some(false) {
            return Err(ConnectorError::parse("Claude /usage: command failed"));
        }
        let text = usage
            .get("result")
            .and_then(Value::as_str)
            .ok_or_else(|| ConnectorError::parse("Claude /usage: no result text"))?;
        parse_claude_usage(text, now)
    }
}

/// `Dec 27, 9:20pm (Europe/Vienna)` or `Jan 2, 2027, 11pm (UTC)`; older versions put
/// ` at ` before the time. Without a year, the one that puts the reset closest to `now`
/// is used.
fn parse_reset(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let (moment, zone) = text.strip_suffix(')')?.split_once(" (")?;
    let zone: Tz = zone.parse().ok()?;
    let (date, time) = moment
        .split_once(" at ")
        .or_else(|| moment.rsplit_once(", "))?;
    let (clock, half) = time.split_at_checked(time.len().checked_sub(2)?)?;
    let (hour, minute) = clock.split_once(':').unwrap_or((clock, "00"));
    let time = format!("{hour}:{minute} {}", half.to_ascii_uppercase());
    let with_year = |date: String| {
        NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%b %d, %Y %I:%M %p")
            .ok()
            .and_then(|naive| zone.from_local_datetime(&naive).earliest())
            .map(|local| local.with_timezone(&Utc))
    };
    if date.contains(',') {
        return with_year(date.to_string());
    }
    [now.year() - 1, now.year(), now.year() + 1]
        .into_iter()
        .filter_map(|year| with_year(format!("{date}, {year}")))
        .min_by_key(|reset| (*reset - now).num_seconds().abs())
}

/// Parse the text of `claude -p /usage` into normalized values.
pub fn parse_claude_usage(
    text: &str,
    now: DateTime<Utc>,
) -> Result<ProviderValues, ConnectorError> {
    let mut windows = Vec::new();
    for line in text.lines() {
        let Some((name, rest)) = line.trim().split_once(": ") else {
            continue;
        };
        if !name.starts_with("Current ") {
            continue;
        }
        let Some(used) = rest
            .split_once("% used")
            .and_then(|(number, _)| number.trim_start_matches('<').parse::<f64>().ok())
            .filter(|used| used.is_finite() && *used >= 0.0)
        else {
            continue;
        };
        let used = used.min(100.0);
        let (label, scope) = match name {
            "Current session" => (name, WindowScope::Account),
            "Current week (all models)" => ("Current week", WindowScope::Account),
            other => (other, WindowScope::Model),
        };
        let reset = rest.split_once("resets ").map(|(_, reset)| reset.trim());
        let resets_at = reset.and_then(|r| parse_reset(r, now));
        windows.push(UsageWindow {
            label: label.to_string(),
            used_percent: Some(used),
            remaining_percent: Some(100.0 - used),
            resets_at,
            // Keep the provider's wording when the time cannot be read.
            resets_text: reset.filter(|_| resets_at.is_none()).map(str::to_string),
            scope,
            ..Default::default()
        });
    }
    if windows.is_empty() {
        return Err(ConnectorError::parse(
            "Claude /usage: no usage lines; reconnect Claude if this persists",
        ));
    }
    Ok(ProviderValues {
        provider: "claude".to_string(),
        windows,
        ..Default::default()
    })
}
