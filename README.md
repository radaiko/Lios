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
Claude through Claude Code, Codex with its own OAuth login and optional LiteLLM traffic counts,
the mail and Paperless MCP clients, Home Assistant, RSS/Atom feeds, CalDAV and the infrastructure
sources),
`crates/server` (append-only SQLite history, 15-minute scheduler, bearer-token JSON
API, mail sync, news feeds, documents, phone uploads and health endpoints).

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo run -p lios-server        # needs LIOS_APP_TOKEN, see below
```

Environment variables:

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `LIOS_APP_TOKEN` | yes | — | bearer token the app sends (min 16 chars) |
| `LIOS_T3_UPLOAD_TOKEN` | no | — | token developer machines use for `POST /v1/t3-usage` (min 16 chars, must differ from `LIOS_APP_TOKEN`; unset makes `/v1/t3-usage` answer 404) |
| `LIOS_HERMES_UPLOAD_TOKEN` | no | — | token Hermes hosts use for `POST /v1/hermes-usage` (min 16 chars, must differ from `LIOS_APP_TOKEN`; unset makes `/v1/hermes-usage` answer 404) |
| `LIOS_BIND` | no | `0.0.0.0:8080` | listen address |
| `LIOS_DB_PATH` | no | `/data/lios.db` | SQLite history path (append-only) |
| `LIOS_SETTINGS_PATH` | no | `connector-settings.json` next to the database | connector settings changed in the app (mode 0600) |
| `LIOS_SNAPSHOT_INTERVAL_SECS` | no | `900` | snapshot interval (15 minutes) |
| `LIOS_STALE_AFTER_SECS` | no | `1800` | age at which a source is reported stale |
| `LIOS_TZ` | no | `UTC` | IANA timezone for server-side day/month boundaries (e.g. `Europe/Vienna`) |
| `OPENROUTER_API_KEY` | for OpenRouter | — | normal OpenRouter API key |
| `OPENROUTER_MANAGEMENT_KEY` | no | — | OpenRouter management key, used only for `GET /api/v1/activity` (weekly/monthly request counts; without it the app leaves them out) |
| `LIOS_CLAUDE_BIN` | no | `claude` | Claude Code binary (included in the container image) |
| `LIOS_CLAUDE_CONFIG_DIR` | no | `/data/claude` | Claude Code's own config and login; keep it on the data volume |
| `LIOS_CODEX_AUTH_PATH` | no | `/data/codex-auth.json` | Codex OAuth token file (written with mode 0600, never stored in the history DB or returned by the API) |
| `LIOS_CODEX_ISSUER` | no | `https://auth.openai.com` | Codex OAuth issuer override (fixture/E2E runs) |
| `LIOS_CODEX_USAGE_URL` | no | `https://chatgpt.com/backend-api/wham/usage` | Codex usage endpoint override (fixture/E2E runs) |
| `LITELLM_BASE_URL` | no | — | LiteLLM proxy base URL; with `LITELLM_API_KEY`, per-day request/token counts are kept in history only (not shown in the Codex UI) |
| `LITELLM_API_KEY` | no | — | dedicated key allowed to read `GET /user/daily/activity` |
| `LIOS_LITELLM_PRICING_KEY` | no | — | read-only LiteLLM key allowed to call only `GET /model/info`; with `LITELLM_BASE_URL`, estimates the cost of T3 usage of `litellm/` models and of Hermes usage without a cost |
| `LIOS_LITELLM_SPEND_KEYS` | no | — | JSON object, machine name to a list of LiteLLM API-key hash prefixes (12+ hex characters); prices aliases without rates from LiteLLM's spend. Needs `LIOS_LITELLM_PRICING_KEY`, `LITELLM_API_KEY` and `LITELLM_BASE_URL` |
| `LIOS_MAIL_ACCOUNTS` | no | — | comma list of account names on the mail MCP server; one activation (`mail:<account>`) each. Accounts can be added, switched off and removed in the app |
| `MAIL_MCP_URL` | no | — | mail MCP server (Streamable HTTP); `/mcp` is added to a URL without a path |
| `MAIL_MCP_TOKEN` | no | — | bearer token for it |
| `LIOS_AI_KEY` | no | — | LiteLLM key of the default local model, used by Mail, News and Documents (with the server's `LITELLM_BASE_URL`); limit it to local models |
| `LIOS_AI_MODEL` | no | `jarvis` | name of the default local model |
| `LIOS_NEWS_PROMPT` | no | — | what the owner wants to read; empty means no prefilter |
| `PAPERLESS_MCP_URL` | no | — | Paperless MCP server (Streamable HTTP); `/mcp` is added to a URL without a path |
| `PAPERLESS_MCP_TOKEN` | no | — | bearer token for it |
| `PAPERLESS_WEB_URL` | no | — | address of Paperless in a browser, for links from the app |
| `LIOS_DOCUMENTS_PROMPT` | no | built in | which documents need action |
| `LIOS_CALDAV_URL` | no | — | CalDAV server for the calendar |
| `LIOS_CALDAV_USERNAME` | no | — | user name for it |
| `LIOS_CALDAV_PASSWORD` | no | — | app password for it |
| `LIOS_HA_INSTANCES` | no | — | comma list of Home Assistant instance names; more can be added in the app |
| `LIOS_HA_<NAME>_URL` | no | — | address of that instance (`<NAME>` in capitals, `_` for spaces and `-`) |
| `LIOS_HA_<NAME>_TOKEN` | no | — | long-lived access token for it |
| `LIOS_HA_SENSOR_STALE_SECS` | no | `86400` | a sensor not reported for longer than this is stale |
| `LIOS_CHECKS` | no | — | comma list of service check names; more can be added in the app |
| `LIOS_CHECK_<NAME>_URL`, `_STATUS`, `_KEYWORD`, `_TIMEOUT_SECS`, `_INSECURE` | no | — | that check: address, expected status (`200` or `200-299`), text the body must hold, timeout (1–30 s, default 10), accept a self-signed certificate |
| `LIOS_PROXMOX_URL`, `_TOKEN` | no | — | Proxmox VE, e.g. `https://pve.example:8006`; token `user@realm!name=secret` |
| `LIOS_PBS_URL`, `_TOKEN` | no | — | Proxmox Backup Server, e.g. `https://pbs.example:8007`; token `user@realm!name:secret` |
| `LIOS_PBS_MAX_AGE_DAYS`, `_TASK_WINDOW_DAYS` | no | `8`, `3` | when a backup is overdue; how far back failed tasks count |
| `LIOS_PBS_EXCLUDE` | no | — | backup groups left out (`id` or `kind/id`, `store:` in front for one datastore), comma or newline list |
| `LIOS_K3S_URL`, `_TOKEN`, `_CA_CERT` | no | in cluster | Kubernetes API for a remote cluster; `_CA_CERT` is the PEM text |
| `LIOS_K3S_EXCLUDE_NAMESPACES`, `_PENDING_MINUTES` | no | —, `10` | namespaces left out; how long a pod may be `Pending` |
| `LIOS_K3S_FAILED_JOB_POD_HOURS` | no | `24` | failed pods of a Job older than this are left out |
| `LIOS_TRUENAS_URL`, `_API_KEY` | no | — | TrueNAS, `https` only |
| `LIOS_PROXMOX_THRESHOLD_PERCENT`, `LIOS_PBS_…`, `LIOS_TRUENAS_…` | no | `90` | usage above this is a warning |
| `LIOS_PROXMOX_INSECURE`, `LIOS_PBS_…`, `LIOS_K3S_…`, `LIOS_TRUENAS_…` | no | `false` | `true` accepts a self-signed certificate |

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
- `POST /v1/t3-usage` — upload token only (`LIOS_T3_UPLOAD_TOKEN`); body
  `{"machine", "since_day", "until_day", "buckets": [{"day", "provider", "model", "uncached_input_tokens", "cached_input_tokens", "cache_creation_tokens", "output_tokens", "reasoning_tokens", "cost_usd", "unpriced_tokens"}]}`.
  One bucket per day, provider and model.
  Replaces that machine's rows in the inclusive day range atomically and records its
  last upload time; other machines stay untouched. Reasoning tokens are already part
  of output tokens and are never added to totals. With `LIOS_LITELLM_PRICING_KEY`,
  usage of `litellm/` models that T3 left unpriced gets an estimated cost (see below).
- `GET /v1/t3-usage` — app token; `periods` for `today`, `7_days` and `30_days` (UTC,
  ending today), each with total `tokens`, `output_tokens`, `cost_usd`,
  `cost_incomplete` when unpriced tokens are present, and `models` sorted by cost
  descending; `estimated_cost_usd` is the part of `cost_usd` estimated from LiteLLM
  rates, and a model with such a part has `cost_source: "litellm_estimated"`;
  `litellm_spend_usd` is the part taken from LiteLLM's spend, and a model with such a part
  and no estimated one has `cost_source: "litellm_spend"` (not an estimate); `machines` lists each machine with `last_uploaded_at` and `stale` after
  one hour without an upload. Empty when no machine ever uploaded.
- `POST /v1/hermes-usage` — upload token only (`LIOS_HERMES_UPLOAD_TOKEN`); body
  `{"machine", "since_day", "until_day", "buckets": [{"day", "provider", "model", "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "reasoning_tokens", "estimated_cost_usd", "actual_cost_usd", "cost_status", "cost_source"}]}`.
  No other fields; one bucket per day, provider, model, status and source. Replaces that
  machine's rows in the day range like `/v1/t3-usage`.
- `GET /v1/hermes-usage` — app token; the same `periods` and `machines` shape as
  `GET /v1/t3-usage`.
- `GET /v1/health/latest` — latest weight with its measurement time, changes for
  `today` / `7_days` / `30_days` / `longer` (each `delta`, `from`, `to` or `null` when
  there is no baseline), the latest weight per day for the last 30 days (`trend`), and a
  `status`: `pending` (nothing uploaded yet), `ok` (last upload within the stale
  window) or `stale` (last upload older than the stale window). Missing values stay
  `null`; the API never reports a missing measurement as 0. Each entry of `sleep.nights` and
  `sleep.last_night` has a `score` (0 to 100, `null` under 3 h asleep), computed by Lios as
  described in [docs/design.md](docs/design.md#sleep-score).

- `GET /v1/recap?period=month|year&value=2026-12|2026` — how a month or year was, computed from
  the stored history (bearer token like the rest): `money`, `health`, `car` and `activity`
  (counts only), each item with `state` (`ok`, `partial`, `no_data`) and `reason`; missing
  values are `null`, never 0. Without `value`, the current period; `previous`, `next` and
  `history.earliest` say how far one can go. Rules in [docs/design.md](docs/design.md).

- `GET /v1/car` and `GET /v1/solar` — per source `status` (`ok`, `stale`, `failed`,
  `not_connected`, `pending`), `error`, `fetched_at` and `values`. Every value has its own
  `state` (`ok`, `stale`, `failed`, `not_configured`), `value`, `unit` and `reason`; a missing
  value is `null`, never 0. Daily history of the last 30 days: `daily` (solar),
  `odometer_daily` and `charged_daily` (car)
- `GET /v1/infrastructure` — per source `status` (`ok`, `stale`, `failed`, `not_connected`,
  `not_configured`, `pending`, `disabled`), `error` and `counts`; `problems` (failed first, then
  warning; `outdated` when its source was not reached since), `healthy` (only of sources that
  are `ok`), total `counts` with `unreached`, and `daily` problem counts per source
- `GET /v1/calendar[?tz=]` — `days` (today and tomorrow, `null` until a source was read), per
  source `status` and `complete`
- `POST /v1/uploads/calendar` — the iPhone's events from yesterday on,
  `{"events": [{"title", "location", "calendar", "all_day", "start", "end"}]}`; replaces the
  upload before; refused while iPhone calendars are off
- `GET /v1/models` — the local models with `model`, where it and the key come from, and
  `used_by`; keys are never returned
- `PUT /v1/models/{name}` — body `{"values": {"model": "...", "key": "..."}}` adds or changes
  one; `DELETE` removes it (refused while in use; for `default` only the app's values go)
- `GET /v1/news[?filter=relevant|all]` — per feed `status` (`ok`, `failed`, `stale`, `pending`),
  prefilter status `ai` (`off`, `needs_key`, `failing`, `ok`; `pending` and `stale` counts),
  `unread_relevant` (`null` until a feed was read) and up to 200 `items` with `verdict`, `score`
  and `reason`
- `POST /v1/news/seen` — body `{"ids": [1]}`
- `POST /v1/news/rerank` — judge the verdicts of an earlier prompt again, in the background
- `GET /v1/documents` — `source` status, `ai` status (`off`, `needs_key`, `failing`, `ok`;
  `pending`), `new_count`, `needs_action_count`, `unclassified_count` (`null` until Paperless
  was read) and up to 200 `items`, newest first, with `needs_action` (`null` while
  unclassified), `reason`, `actions`, `new` and `url`
- `POST /v1/documents/seen` — body `{"ids": [1]}`
- `GET /v1/mail[?since=<time>]` — per account `status` (`ok`, `not_connected`, `stale`) with
  `error_kind` and `reason`, `last_success_at` and counts per category of mail new since
  `since` (default: when the Mail screen was last opened); total `counts`, `complete`,
  `classifier` status and the newest 200 mails. Counts are `null`, never 0, when nothing was
  ever fetched.
- `POST /v1/mail/opened` — body `{"seen_until": "<generated_at of the shown list>"}`
- `POST /v1/mail/read` — body `{"items": [{"account", "email_id"}]}`; queued, sent at the next
  sync. Each mail's `read_state` is `unread`, `pending`, `read` or `failed`.
- `POST /v1/mail/action` — body `{"action": "archive" | "delete", "items": [...]}`; sent right
  away. The mail leaves the list; if the mail server refuses, it returns with `failed_action`.
  `delete` moves the mail to the account's Trash, never removing it for good.
- `POST /v1/mail/bucket` — body `{"account", "email_id", "bucket"}`; corrects a category and
  remembers it for the sender

### Mail

Set up in the app under Settings → Connectors → Mail: server URL and token, the local model
to use, and the accounts. The variables above are the defaults; a value from the app wins,
secrets are never returned, and changes apply at once. A URL entered in the app needs a token
entered in the app. The LiteLLM address is `LITELLM_BASE_URL` from the server only, not the
one entered for Codex traffic.

Every snapshot interval the server reads new INBOX mail of each configured account from an
[mcp-email-server](https://pypi.org/project/mcp-email-server/) endpoint (tested with 1.17.0),
starting 7 days back. It uses four tools only: `list_available_accounts`,
`list_emails_metadata`, `get_emails_content`, `mark_emails_as_read`, `archive_emails`, and
`list_mailboxes` with `move_emails` to delete into the Trash; it cannot send, draft or delete
for good. The mail server must allow the `organize` mutation class. Each new mail is sorted by the local model into important, action needed,
FYI or newsletter; a mail the model could not sort stays visible as unclassified and is
retried.

The database keeps, per mail, the account, id, subject, sender name and address, date, the
first 200 characters of the text, category and read state — no body, HTML or attachments.
Backups of the database therefore contain these. "Read" means marked through Lios; reading a
mail elsewhere is not detected.

### Local models

Settings → Local models in the app lists the models behind LiteLLM, each with a name in Lios,
the model name and its key. `default` comes from `LIOS_AI_MODEL` and `LIOS_AI_KEY`; a value from
the app wins. Mail, News and Documents each choose one. All must be local: mail and document text go to them. A model
or key saved for Mail by an earlier version becomes `default`.

### Calendar

Settings → Connectors → Calendar has one connector per source; turn off what you do not use.
Today and tomorrow are shown behind the Calendar tile on Daily. An event that two sources hold
with the same title and time is listed once.

- **iPhone calendars:** the app reads Apple's calendar store (it asks for full access) and sends
  the events from yesterday to a week ahead each time it loads Daily, so this source is as
  current as the last time the app was open. Declined and cancelled events are left out.
- **CalDAV:** server URL, user name and app password (for iCloud `https://caldav.icloud.com/`
  and an app-specific password; for Nextcloud `https://<host>/remote.php/dav/`). Lios only
  reads, every snapshot interval, all of the account's event calendars. Recurring events are
  written out by Lios. The password is sent to the entered server only, and over HTTPS to
  sibling hosts of it.

The database keeps title, time, location and calendar name of the current view only, and per day
the number of events.

### News

Set up in the app under Settings → Connectors → News: the prefilter prompt, the local model to
use, and the feeds (URL, display name, optional include and exclude words). The server starts
with a few public AI feeds; remove or add any. As with mail, the variables above are the
defaults and the LiteLLM address comes from the server environment only.

Every snapshot interval each feed is read (RSS 2.0 or Atom, with conditional GET). The first
read of a feed only records what it holds; later articles are listed once, recognized by GUID or
link, at most 30 per feed and read. A feed that cannot be read is reported with the reason.

Unjudged items go to the model in batches of 20: title, source and the first 200 characters of
the snippet. It answers keep or not, a score and a one-line reason. Calls disable LiteLLM
fallbacks, but which model the name stands for is LiteLLM's decision, so restrict the key there.
While there is no prompt, key or usable answer, items are shown unranked. After a prompt change
old verdicts stay, marked, until you ask for a re-rank. An empty prompt switches the prefilter
off. The database keeps title, link, source, a snippet of up to 300 characters and the verdict,
never the article text.

### Documents

Set up in the app under Settings → Connectors → Documents: URL and token of the Paperless MCP
server, the Paperless web address for links (optional), what needs action, and the local model.
The variables above are the defaults; as with mail, a URL entered in the app needs a token
entered in the app, and the LiteLLM address comes from the server environment only.

Every snapshot interval Lios lists the documents added to
[Paperless-ngx](https://docs.paperless-ngx.com/) through
[paperless-mcp](https://github.com/baruchiro/paperless-mcp) (tested with 2.3.1). The first read
only records what is there; documents added later are new until opened in the app. Lios uses
two tools, `list_documents` and `get_document_content`, and never uploads, changes or deletes.
The server itself offers tools that do, so give Lios its own token.

For each new document the local model gets title, correspondent, type, tags, date and the first
4000 characters of the text, with your prompt, and answers whether it needs action and why.
Calls disable LiteLLM fallbacks, but which model the name stands for is LiteLLM's decision, so
restrict the key to local models there. Without a key or with a failing model, documents are
listed as unclassified and retried. An empty prompt switches classification off. A changed
prompt applies to documents not yet classified.

The database keeps, per new document, the Paperless id, title, correspondent, type, tags,
dates, the first 200 characters of the text and the verdict; of older documents at most the id;
and per day the number of new documents and of those needing action. A changed MCP URL is
treated as another archive: the list is dropped and the next read starts over. A document
deleted in Paperless stays listed.

### Car and Solar (Home Assistant)

Set up in the app under Settings → Connectors → Home Assistant. Each instance has its own
URL, long-lived access token and status; a value from the app wins over the variables above,
the token is never returned, and a URL entered in the app needs a token entered in the app.

Which entity means what is mapped per instance in the app; nothing is built in. Every role
is optional and an unmapped one shows "not configured":

- Car: battery percent, range, charging state, charging power, charged energy (a cumulative
  kWh counter, e.g. of a wall box), odometer, locks, windows and doors, location
- Solar: current production, production today, lifetime production counter, grid power,
  home battery percent and power

Units come from the entity (`W`/`kW`/`MW`, `Wh`/`kWh`/`MWh`; range and odometer keep theirs).
"Today" uses the today counter when it is usable and otherwise the lifetime counter less its
value at midnight. For a lock, `binary_sensor` "on" means unlocked.

Lios only reads: `GET /api/states`, and `recorder/statistics_during_period` over the
WebSocket API. It never calls a service. The token itself can do more, so give Lios its own
user without administrator rights. A self-signed certificate is not accepted.

Daily production and charged energy are kept permanently. The first sync fills past days
from Home Assistant's long-term statistics, as far back as they go, in pages of 31 days;
later syncs add the finished days, also after a downtime. The odometer is kept per day from
the first sync on. A day without data has no entry. The database also keeps every snapshot,
**including the car's location**, so its backups hold a location history.

### Infrastructure

Settings → Connectors → Infrastructure has five connectors, each with its own settings, status
and poll, so that a slow or failing one holds no other back. All of them only read (`GET`
requests; for TrueNAS, query methods over its WebSocket API): Lios never restarts, changes or acknowledges anything. A value set in the app wins
over the variables above, secrets are never returned, and a URL entered in the app needs the
token entered in the app. A source that is not reached, or only in part, is reported as such and
never counts as "no problems".

| Connector | Reports | Read-only access to give it |
|---|---|---|
| Service checks | per configured address: HTTP status, optional text, latency | none; this is how "service unreachable" is checked |
| Proxmox VE | nodes online, CPU/RAM/root disk; VMs and containers with "start at boot" that are not running | API token with role `PVEAuditor` on `/` |
| Proxmox Backup Server | age of each group's last backup, failed tasks, datastore usage | API token with role `Audit` on `/` (user and token) |
| Kubernetes (k3s) | nodes, failing and long-pending pods, workloads short of replicas, Longhorn volumes | `k8s/rbac.yaml`: the `view` role plus nodes and Longhorn volumes |
| TrueNAS | pool health and usage, disks, active alerts, failed SMART tests | API key of a user with the read-only admin role |

"Accept a self-signed certificate" switches certificate checking off for that source, so
whoever can intercept the connection can read the token; for k3s prefer the CA certificate.

TrueNAS is read over its JSON-RPC 2.0 WebSocket API (`wss://…/api/current`), so it needs
TrueNAS 25.04 or newer. Lios logs in with the API key and calls only `pool.query`, `alert.list`
and `smart.test.results`; TrueNAS 25.10 dropped the last one, so failing disks show through its
alerts only. TrueNAS revokes an API key that arrives
over plain HTTP, so Lios refuses to send it that way.

The database keeps the last findings per source and, per day, the number of failed and warning
findings.

### Health data and backup

Phone-only weight, steps and sleep arrive through `POST /v1/uploads/health`. Two tables hold it in
the SQLite file:

| Table | Contents |
|---|---|
| `health_measurements` | `kind`, `client_id` (HealthKit sample UUID), `metric`, `value`, `unit`, `measured_at`; primary key `(kind, client_id)` |
| `uploads` | `kind` → `last_uploaded_at`, when the phone last uploaded for that kind |

The SQLite database file (`LIOS_DB_PATH`) is what backup and restore cover. A whole-file
backup includes these tables along with the AI usage history; a table-selective backup
must include `health_measurements` and `uploads` too. To verify a backup, check that both
tables are present and restore by replacing the database file while the server is stopped.

### T3 Code usage

The AI Usage tab also shows token usage and estimated API-price cost from T3 Code on
the developer machines. The server runs in k3s and cannot run commands there, so each
machine pushes its own numbers.

1. Set `LIOS_T3_UPLOAD_TOKEN` in the server secret to a random value of at least 16
   characters that differs from `LIOS_APP_TOKEN`. The optional key is in
   `k8s/secret.example.yaml` and `k8s/deployment.yaml`. Without it both methods of
   `/v1/t3-usage` answer 404.
2. On each developer machine, copy `scripts/lios-t3-usage.py` to
   `~/.local/bin/lios-t3-usage.py` and copy `scripts/lios-t3-usage.service` and
   `scripts/lios-t3-usage.timer` to `~/.config/systemd/user/`.
3. Create `~/.config/lios/t3-usage.env` (mode 0600), for example:

   ```sh
   LIOS_URL=https://lios.example
   LIOS_T3_UPLOAD_TOKEN=replace-with-the-upload-token
   LIOS_T3_MACHINE=workstation
   ```

   `LIOS_T3_UPLOAD_TOKEN_FILE` can point to a file containing the token instead of
   putting it in the environment. `LIOS_T3_MACHINE` is required for both uploads and
   `--dry-run`; there is no hostname fallback, so two T3 data sets on one host can use
   different names and never overwrite each other. The unit's `PATH` includes
   `~/.local/bin`, `/usr/local/bin`, `/usr/bin` and `/bin`; if `t3` is installed
   elsewhere (for example under nvm), override `PATH` in the env file. The token is
   never printed.
4. Enable the timer:

   ```sh
   systemctl --user daemon-reload
   systemctl --user enable --now lios-t3-usage.timer
   systemctl --user list-timers lios-t3-usage.timer
   journalctl --user -u lios-t3-usage.service
   ```

Every 15 minutes the collector runs `t3 usage tokens` for the last 7 UTC days
including today (`--days 1..400` changes the range) and keeps only the fields the
server needs. The default is short because T3 reads Claude logs, which are pruned
after about 30 days: re-uploading a longer range would replace server history for days
whose logs are already gone. For the first run, backfill once with `--days 30`. Buckets
that share day, provider and model are summed. `--input FILE` reads saved command
output instead of running `t3` (it must carry valid `sinceDay`/`untilDay`), and
`--dry-run` prints the payload without sending it. A partial scan is refused: unresolved
`accessRequests`, skipped files or a source status other than `ok`/`missing` fail with
a short message, while malformed records only print a warning. Uploads refuse HTTP
redirects (so the bearer token is never forwarded) and require HTTP 200 with an
`accepted` count matching the buckets sent. Cost is an estimate at API list prices, not
a subscription charge; the API flags periods with unpriced
tokens as `cost_incomplete`, which the app does not show.

T3 has no prices for LiteLLM aliases such as `litellm/deepseek-cheap`. With
`LIOS_LITELLM_PRICING_KEY` and `LITELLM_BASE_URL` set, the server reads the alias's rates
from LiteLLM's `GET /model/info` (cached for one hour) when an upload contains such usage,
and marks the result as an estimate. An alias without input and output rates (for example
an auto router) is priced from LiteLLM's spend (below) or stays unpriced. A failed request
also leaves it unpriced; the upload still succeeds.
The rates are those at upload time, so each upload reprices its whole day range: with the
default collector, the last 7 days follow the current rates and older days keep theirs.
Days uploaded before this was set up stay unpriced until they are uploaded again. A machine
whose last upload is older than an hour is shown as stale.

The database tables are `t3_usage_buckets` and `t3_usage_machines`; like the rest of
the SQLite file they are covered by a whole-file backup. The append-only snapshot
history is not changed.

An auto router sends each request to another model, so it has no rates. For it the server
can take what LiteLLM says was spent, from `GET /user/daily/activity` with
`LITELLM_API_KEY` (cached for one hour):

```sh
LIOS_LITELLM_SPEND_KEYS='{"example-host": ["0123456789ab"]}'
```

The names are the machine names of the uploads, the values the start of each LiteLLM key
hash that machine uses. The spend of those keys for the alias on the bucket's UTC day is
the cost (`cost_source: "litellm_spend"`, shown as "LiteLLM spend"); a spend of 0 means
free. Without a day, group or matching key the usage stays unpriced, and the log names the
key hashes LiteLLM did report, to fill the mapping with. It is the spend of the whole key,
so give each machine a key of its own: a key listed for two machines switches the feature
off, and a machine that reports the same key's usage through both T3 and Hermes is counted
twice.

### Hermes Agent usage

The AI Usage tab shows the token usage of Hermes Agent hosts on its Cost and Tokens pages, alongside T3.

1. Set `LIOS_HERMES_UPLOAD_TOKEN` in the server secret (same rules as the T3 token).
2. On each Hermes host, as the user that runs Hermes, copy `scripts/lios-hermes-usage.py`
   to `~/.local/bin/` and `scripts/lios-hermes-usage.{service,timer}` to
   `~/.config/systemd/user/`.
3. Create `~/.config/lios/hermes-usage.env` (mode 0600):

   ```sh
   LIOS_URL=https://lios.example
   LIOS_HERMES_UPLOAD_TOKEN=replace-with-the-upload-token
   LIOS_HERMES_MACHINE=agent-host
   ```

   `LIOS_HERMES_UPLOAD_TOKEN_FILE` can name a file with the token instead.
   `LIOS_HERMES_MACHINE` is required; there is no hostname fallback.
4. Check with `set -a; . ~/.config/lios/hermes-usage.env; set +a;
   python3 ~/.local/bin/lios-hermes-usage.py --dry-run`, then enable the timer:

   ```sh
   systemctl --user daemon-reload
   systemctl --user enable --now lios-hermes-usage.timer
   journalctl --user -u lios-hermes-usage.service
   ```

   A user timer only runs while the user has a session, unless lingering is on
   (`loginctl enable-linger`).

Every 15 minutes the collector reads `~/.hermes/state.db` and every
`~/.hermes/profiles/<name>/state.db` read-only, and uploads the last 30 UTC days
(`--days 1..400`), so the first run fills every period the app shows. All profiles count as
one machine.
`HERMES_PROFILE` (a name or comma list; the root database is `default`) limits the upload,
which then replaces the machine's days with only those profiles. If a database cannot be
read, nothing is uploaded; unreadable rows are skipped with a count. Only day, provider,
model, token counts and cost fields leave the host.

A session's usage counts on the UTC day it was last used, so a long session moves to its
newest day with its whole total. The 30-day upload replaces the day it moved away from;
with a shorter `--days`, a resumed session can be counted twice (see `docs/design.md`).

Hermes writes a cost of 0 for models it cannot price. A cost is used only when Hermes
names both its status and its source; everything else is priced by the server from
LiteLLM's `/model/info` as for T3, marked as an estimate, taken from LiteLLM's spend
(for `billing_provider` `litellm`), or left unpriced.

The database tables are `hermes_usage_buckets` and `hermes_usage_machines`.

### Connector settings

Settings → Connectors in the app lists every data source, grouped by area (AI usage,
Health, Car and Solar, Mail, Calendar, News, Documents, Infrastructure), and can turn each on or off and change its credentials. While Apple Health is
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
The app is organized as tabs: Daily, Mail, News, Health and AI Usage. Daily has a tile
per indicator; the Car, Solar and Infrastructure tiles open their detail screens. Below them, "Month
and year recap" shows one period at a time: money, health and energy, car and activity, with
what is missing or partial marked. Set the server base URL and
bearer token in Settings, behind the gear on Daily (saved automatically on the device).

The Health tab reads body weight, steps and sleep from Apple Health (HealthKit,
read-only; the `com.apple.developer.healthkit` entitlement and
`NSHealthShareUsageDescription` are in `app/ios/project.yml`). It uploads on app open and
on pull to refresh. Weight follows a HealthKit anchor: the first time all history, later
only new and deleted samples. Steps (hourly totals, already de-duplicated by Health) and
time asleep are sent for the last 35 days and replace what the server holds for that time.

Settings → Health chooses which of weight, sleep and steps the tab shows (display only, all on
by default). Each night has a sleep score, shown for last night, in the chart and in a row per
night.

On top is the one thing worth saying about today: a short or long night, a quiet or active
day, or a real move in weight, each against your own usual (the last 28 days), not a fixed
goal. Below are bed and wake times of the last 14 nights with your usual ones, today's
steps against your usual by the same time of day, and the weight smoothed over about a
week with the single readings faded. There is no comparison before a week of data and no
verdict when the last upload is stale; missing values are shown as "—", never 0. Days and
nights follow the phone's timezone (`GET /v1/health/latest?tz=`).

The AI Usage tab has three pages behind a segmented control: Limits, Cost and Tokens. Refresh
alerts show on every page, and pull to refresh works on every page.

Limits answers which of Claude and Codex to use. On top is one sentence of advice, when there
is something to act on, and a short pace line. Below, each provider (Claude, Codex) has a header
and a compact card per window (Session, Weekly and any per-model extras): the remaining
percentage, the verdict with the exact reset time, a bar filled to the remaining share in the
provider's colour with a marker for the time remaining, and a reset countdown (once the reset
has passed it says so and is dimmed). The weekly graph and the "Week resets"
line are in a collapsed "Week trend" disclosure. There is no projection during the first tenth
of a window, and values that are not current take no part in the recommendation. A null
`recommendation` means nothing to act on. Per-model weekly windows show only when reached or
about to be. Missing values are never shown as 0% or 100%. `GET /v1/ai-usage/latest` carries
all of this in `overview`. One Connectors section holds all connectors: OpenRouter always, and
Claude or Codex only when something is wrong. Each shows its name, status badge and, for
OpenRouter, the balance with the days it lasts at recent spend; request counts and activity
notes sit behind a disclosure and request counts show only when a management key is set. A
non-OK connector shows its last good time, its Connect/Reconnect button and a collapsible
Details with the last attempt and error; its values are greyed. A connector that is off or
not connected is not in the graph.

Cost and Tokens share the Today / 7 days / 30 days period picker and the Total | T3 | Hermes
source switcher (shown when more than one source has data). Cost has the estimated total at
API prices, not a subscription charge, with ranked model rows by cost; Tokens shows the token
total, the output token count and ranked model rows by tokens. On Total, one row each for T3
and Hermes shows its value, its share and the other metric. Model rows show the provider/source
caption and share of the known total, with a thin provider-coloured bar (anthropic orange,
openai blue, otherwise teal); the Cost page marks a LiteLLM estimate with "≈" and shows "—"
when there is no cost. All-zero model rows are left out, as are periods with no positive tokens
or cost. Up to five model rows are shown, with a button for the rest, and a collapsed "About
these numbers" disclosure explains the estimate markers and reasoning tokens. A source
has data when its response has machines. Total is offered only when both T3 and Hermes have
data and were loaded for the same day; with a single source the switcher is hidden and the
section header names the source. Stale machines are flagged with the machine name and last
upload time (more than one behind a disclosure); a failed refresh keeps the last loaded values
with per-source errors in collapsible details. When both responses are 404 the pages show the
per-source errors if any, otherwise "No usage data." (nothing while the first load runs); a
source that answered with no machines shows "No machine has uploaded yet.", and a period with
no usage shows an empty state without hiding the switcher. Missing values are shown as "—",
never 0.

## License

Proprietary, source-available. See [LICENSE](LICENSE): you may read this code, but you
may not use, copy, modify or distribute it without written permission from the owner.
