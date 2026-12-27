# Lios

**Life OS** — a plugin-based server with a mobile app: my own Life OS on top of my
personal data.

- **Server:** Rust, runs as a container. Plugins are first-party connectors compiled into
  the server; each owns one area of life (AI usage, notes, tasks, health, finance, …)
  and stores its data on the self-hosted server.
- **Mobile app:** SwiftUI, talks to that server over VPN/LAN only, so the data stays private.
- **Plugins:** written only by the project owner for now. Opening them up to others may
  come later, if the system proves good.

Requirements and design live in [docs/requirements.md](docs/requirements.md) and
[docs/design.md](docs/design.md).

> Status: early. Slice 1 (AI usage: server, connectors, SwiftUI screen) is in use; the
> Health tab (Apple Health weight upload, latest values, changes and 30-day trend) is
> being added.

## Server

Workspace: `crates/connector-sdk` (connector trait), `crates/connectors` (OpenRouter,
Claude through Claude Code, Codex with its own OAuth login and optional LiteLLM traffic counts),
`crates/server` (append-only SQLite history, 15-minute scheduler, bearer-token JSON
API, mail sync, phone uploads and health endpoints).

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -p lios-server        # needs LIOS_APP_TOKEN, see below
```

Environment variables:

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `LIOS_APP_TOKEN` | yes | — | bearer token the app sends (min 16 chars) |
| `LIOS_BIND` | no | `0.0.0.0:8080` | listen address |
| `LIOS_DB_PATH` | no | `/data/lios.db` | SQLite history path (append-only) |
| `LIOS_SETTINGS_PATH` | no | `connector-settings.json` next to the database | connector settings changed in the app (mode 0600) |
| `LIOS_SNAPSHOT_INTERVAL_SECS` | no | `900` | snapshot interval (15 minutes) |
| `LIOS_STALE_AFTER_SECS` | no | `1800` | age at which a source is reported stale |
| `LIOS_TZ` | no | `UTC` | IANA timezone for server-side day/month boundaries (e.g. `Europe/Vienna`) |
| `OPENROUTER_API_KEY` | for OpenRouter | — | normal OpenRouter API key |
| `OPENROUTER_MANAGEMENT_KEY` | no | — | OpenRouter management key, used only for `GET /api/v1/activity` (weekly/monthly request counts; without it the app shows "needs management key") |
| `LIOS_CLAUDE_BIN` | no | `claude` | Claude Code binary (included in the container image) |
| `LIOS_CLAUDE_CONFIG_DIR` | no | `/data/claude` | Claude Code's own config and login; keep it on the data volume |
| `LIOS_CODEX_AUTH_PATH` | no | `/data/codex-auth.json` | Codex OAuth token file (written with mode 0600, never stored in the history DB or returned by the API) |
| `LIOS_CODEX_ISSUER` | no | `https://auth.openai.com` | Codex OAuth issuer override (fixture/E2E runs) |
| `LIOS_CODEX_USAGE_URL` | no | `https://chatgpt.com/backend-api/wham/usage` | Codex usage endpoint override (fixture/E2E runs) |
| `LITELLM_BASE_URL` | no | — | LiteLLM proxy base URL; with `LITELLM_API_KEY`, per-day request/token counts are kept in history only (not shown in the Codex UI) |
| `LITELLM_API_KEY` | no | — | dedicated key allowed to read `GET /user/daily/activity` |
| `LIOS_MAIL_ACCOUNTS` | no | — | comma list of account names on the mail MCP server; one activation (`mail:<account>`) each. Accounts can be added, switched off and removed in the app |
| `MAIL_MCP_URL` | no | — | mail MCP server (Streamable HTTP); `/mcp` is added to a URL without a path |
| `MAIL_MCP_TOKEN` | no | — | bearer token for it |
| `LIOS_AI_KEY` | no | — | LiteLLM key for mail classification (uses the server's `LITELLM_BASE_URL`); limit it to the local model |
| `LIOS_AI_MODEL` | no | `jarvis` | local model that classifies mail |

Endpoints (all except `/healthz` require `Authorization: Bearer <LIOS_...>`):

- `GET /healthz`
- `GET /v1/connectors` — every connector with its on/off state, status and settings;
  secret values are never returned
- `PUT /v1/connectors/{id}` — body `{"enabled": false}` and/or
  `{"values": {"api_key": "..."}}`; a `null` value removes what was set in the app
- `POST /v1/connectors/{id}/disconnect` — remove the Claude or Codex login
- `GET /v1/ai-usage/latest`
- `GET /v1/ai-usage/history?provider=openrouter&limit=100`
- `POST /v1/codex/connect` — start the Codex device-code login; returns `flow_id`,
  `verification_url`, `user_code`, `interval_seconds` and `expires_in_seconds`
- `GET /v1/codex/connect/{flow_id}` — poll the login: `pending`, `connected`,
  `expired`, or `failed` (the app shows the verification URL and user code and polls
  until the browser approval completes)
- `POST /v1/claude/connect` — start `claude auth login`; returns `flow_id`,
  `verification_url` and `expires_in_seconds`
- `POST /v1/claude/connect/{flow_id}/code` — body `{"code": "..."}`, the code the browser
  shows after approval; returns `connected` or `failed`
- `POST /v1/uploads/health` — upload weight measurements and sample deletions from the
  phone (`measurements: [{id, metric, value, unit, measured_at}]` and optional
  `deleted_ids: [id]`, max 5000 of each per request; metric `weight`, unit `kg`,
  value `0 < value < 1000`). Measurements are upserted by `(kind, client_id)`, so
  re-sending the same HealthKit sample UUIDs is idempotent; ids in `deleted_ids` are
  removed for that kind, and re-sending a deletion is a no-op. Measurements, deletions
  and the upload timestamp are committed together. The response carries `accepted`,
  `deleted` and `last_uploaded_at`.
- `GET /v1/health/latest` — latest weight with its measurement time, changes for
  `today` / `7_days` / `30_days` / `longer` (each `delta`, `from`, `to` or `null` when
  there is no baseline), the latest weight per day for the last 30 days (`trend`), and a
  `status`: `pending` (nothing uploaded yet), `ok` (last upload within the stale
  window) or `stale` (last upload older than the stale window). Missing values stay
  `null`; the API never reports a missing measurement as 0.

- `GET /v1/mail[?since=<time>]` — per account `status` (`ok`, `not_connected`, `stale`) with
  `error_kind` and `reason`, `last_success_at` and counts per category of mail new since
  `since` (default: when the Mail screen was last opened); total `counts`, `complete`,
  `classifier` status and the newest 200 mails. Counts are `null`, never 0, when nothing was
  ever fetched.
- `POST /v1/mail/opened` — body `{"seen_until": "<generated_at of the shown list>"}`
- `POST /v1/mail/read` — body `{"items": [{"account", "email_id"}]}`; queued, sent at the next
  sync. Each mail's `read_state` is `unread`, `pending`, `read` or `failed`.
- `POST /v1/mail/bucket` — body `{"account", "email_id", "bucket"}`; corrects a category and
  remembers it for the sender

### Mail

Set up in the app under Settings → Connectors → Mail: server URL and token, local model and
its key, and the accounts. The variables above are the defaults; a value from the app wins,
secrets are never returned, and changes apply at once. A URL entered in the app needs a token
entered in the app. The LiteLLM address is `LITELLM_BASE_URL` from the server only, not the
one entered for Codex traffic.

Every snapshot interval the server reads new INBOX mail of each configured account from an
[mcp-email-server](https://pypi.org/project/mcp-email-server/) endpoint (tested with 1.17.0),
starting 7 days back. It uses four tools only: `list_available_accounts`,
`list_emails_metadata`, `get_emails_content` and `mark_emails_as_read`; it cannot send, move,
delete or draft. Each new mail is sorted by the local model into important, action needed,
FYI or newsletter; a mail the model could not sort stays visible as unclassified and is
retried.

The database keeps, per mail, the account, id, subject, sender name and address, date, the
first 200 characters of the text, category and read state — no body, HTML or attachments.
Backups of the database therefore contain these. "Read" means marked through Lios; reading a
mail elsewhere is not detected.

### Health data and backup

Phone-only weight arrives through `POST /v1/uploads/health`. Two tables hold it in
the SQLite file:

| Table | Contents |
|---|---|
| `health_measurements` | `kind`, `client_id` (HealthKit sample UUID), `metric`, `value`, `unit`, `measured_at`; primary key `(kind, client_id)` |
| `uploads` | `kind` → `last_uploaded_at`, when the phone last uploaded for that kind |

The SQLite database file (`LIOS_DB_PATH`) is what backup and restore cover. A whole-file
backup includes these tables along with the AI usage history; a table-selective backup
must include `health_measurements` and `uploads` too. To verify a backup, check that both
tables are present and restore by replacing the database file while the server is stopped.

### Connector settings

Settings → Connectors in the app lists every data source, grouped by area (AI usage,
Health), and can turn each on or off and change its credentials. While Apple Health is
off, uploads are refused and the phone catches up when it is on again. The variables
above are the defaults; a value set in the app wins until it is removed there. A
connector that is off is not fetched and is left out of `/v1/ai-usage/latest`; its
history stays. The settings file holds keys in plain text and is not part of the
database, so back it up separately if it should survive a restore.

### Claude login

The server runs the unmodified Claude Code CLI. "Connect Claude" in the app starts
`claude auth login`, you approve on claude.ai in the phone's browser and paste the shown
code back, and Claude Code stores its login under `LIOS_CLAUDE_CONFIG_DIR`. Lios never
reads or stores Claude tokens. Usage comes from `claude -p /usage`, which makes no model
request; it is text output, so a Claude Code update can break the parsing (the source
then shows "failed"). Extra-usage spend is not reported.

### Codex login

Codex uses Lios' own ChatGPT login through the Codex device-code flow: the server asks
for a user code, the user approves it in the browser, and the resulting access/refresh
tokens are stored in `LIOS_CODEX_AUTH_PATH` (default `/data/codex-auth.json`, mode
0600). Tokens are never logged, never written to the history database and never
returned by the API. Access tokens are refreshed at `https://auth.openai.com/oauth/token`;
refresh tokens rotate, and a rotated pair is written atomically (temp file + rename) so
a crash cannot truncate the file. A rejected login or refresh clears the stored tokens,
reports `not_connected` and never shows 0% or 100%; any last good values stay visible
under the normal stale rules. When the device-code flow completes, the server fetches
and stores a Codex snapshot before answering `connected`, so the app's reload already
shows the current values. If LiteLLM traffic counts are configured, their per-day
history is still recorded when Codex is not connected, its login is rejected or the
usage endpoint fails.

Container:

```sh
docker build -t lios-server:0.1.0 .
docker run --rm -p 8080:8080 -v lios-data:/data \
  -e LIOS_APP_TOKEN=... -e OPENROUTER_API_KEY=... lios-server:0.1.0
```

Generic k3s manifests are in `k8s/` (PVC, Deployment, ClusterIP Service, secret example).
There is no Ingress: the service is reachable on the LAN/VPN only.

## App

SwiftUI app in `app/ios` (xcodegen `project.yml`, bundle id `dev.radaiko.lios`).
The app is organized as tabs: Daily (placeholder until that section is added), Mail,
Health, AI Usage, and Settings. Set the server base URL and bearer token in the Settings
tab (saved automatically on the device).

The Health tab reads body weight from Apple Health (HealthKit, read-only; the
`com.apple.developer.healthkit` entitlement and `NSHealthShareUsageDescription` are in
`app/ios/project.yml`). On app open and on pull to refresh the app uploads weight
samples in kg: the first time all history in batches of up to 5000 samples, later only
samples newer than the stored high-water mark (re-uploading the latest sample when
there is nothing new, which is idempotent). It shows the latest weight with its date
and upload time, changes today / 7 days / 30 days / longer, and a 30-day trend chart.
Health access denied or empty, upload errors, and the server's `pending` and `stale`
states are shown explicitly; missing values are shown as "—", never 0.

The AI Usage tab lists each source with its
status (OK / stale / failed / not connected), when the values were fetched, usd limits,
balance and spend, and supports pull to refresh. For OpenRouter it shows the account
balance, account spend today and the number of requests for the last 7 completed UTC
days and the current UTC month (today excluded; activity days are UTC). Per-API-key
values (key limit/remaining and key spend) are not shown.

For Claude it shows the used share of the session and week windows with reset times, and
a "Connect Claude" button ("Reconnect Claude" after a failure).

For Codex it shows the share still **available** (`100 - used_percent`) for the 5-hour
and weekly windows, with reset times and the plan. Request and token counts are still
recorded in history when LiteLLM is configured, but are not shown. When Codex is not
connected the section shows "not connected" with a "Connect Codex" button that starts
the device-code flow and displays the verification URL and user code until the login
completes; it never shows 0% or 100% in place of missing data.

## License

Proprietary, source-available. See [LICENSE](LICENSE): you may read this code, but you
may not use, copy, modify or distribute it without written permission from the owner.
