# Lios — Design

Status: draft, 2026-12-26. Architecture: what the server is, what connectors and AI
backends are, what the mobile app does, and how history is kept.
Where this differs from [requirements.md](requirements.md), requirements.md wins.

## Product context

One owner, one server, one iPhone app. Open the app for 30 seconds and know: car status,
financial gain or loss, anything down, weight trend, solar production, new mail per
category, and AI usage. Sections arrive in slices, starting with AI usage.

| Section       | Data                                                                 | Source |
|---------------|----------------------------------------------------------------------|--------|
| AI usage      | used and remaining per limit with reset time; spend today/month; prepaid balance | provider APIs (OpenRouter), Claude Code, LiteLLM |
| Car           | battery/range, charging, unlocked/open, location                     | Home Assistant (first); direct car connector later |
| Solar         | production                                                           | Home Assistant |
| Finance       | investment change and net worth change, separately, today/month     | banks and brokers (automatic fetch, unofficial APIs/scraping OK) |
| Health        | weight and trend                                                     | Apple Health, read on the phone |
| Infrastructure| host/VM down, service unreachable, backup failed/overdue, disk       | HTTP checks, Proxmox VE, Proxmox Backup Server, Kubernetes, TrueNAS |
| Mail          | new since last read by category; opening marks read                  | mail MCP server |
| Calendar      | today and tomorrow                                                   | calendar MCP server |
| Documents     | new count with action items highlighted                              | document archive MCP server |
| News          | AI-prefiltered feed from a stored custom prompt                      | news feeds + AI backend |

## Constraints that shape the architecture

- **Reachable over VPN only.** Nothing is exposed publicly: no public Ingress, no
  tunnel, no public DNS. The app and the server talk HTTPS/JSON over the VPN/LAN.
- **No push notifications.** The server never calls APNs. The app pulls on open and
  on pull-to-refresh; data is at most 15 minutes old on the server side.
- **No background upload from the app.** Phone-only data (Apple Health) is uploaded
  when the app is opened; the app catches up after being offline or off the VPN.
- **One outside write:** marking mail as read. Every other connector is read-only.
- **Plugins are first-party.** Connectors are Rust code compiled into the server.
  No third-party runtime, no WASM, no manifest interpreter.
- **Data stays home.** Mail, documents and finance are processed by local models only.

## Architecture at a glance

```
  external sources            home server (Rust, container)               iPhone (Swift)
  ─────────────────           ─────────────────────────────               ───────────────
  OpenRouter / Claude  ──┐    ┌──────────────────────────┐
  LiteLLM (Codex)      ──┤    │ connectors               │
  Home Assistant       ──┼───▶│  native Rust HTTP        │
  mail/calendar/docs   ──┤    │  MCP client              │
  banks, brokers       ──┤    ├──────────────────────────┤
  monitoring, news     ──┤    │ append-only history      │◀───────────────▶  HTTPS/JSON
  AI backends          ──┘    │ scheduler (15 min)       │   over VPN/LAN    (pull only)
                              │ API (bearer token)       │
                              └──────────────────────────┘
                                   ▲
                                   │ POST uploads (weight, health)
                              iPhone app
```

- **Server** — Rust, runs as a container on the home server (k3s in practice). Owns
  storage, scheduling, credentials and the API the app talks to.
- **Connectors** — pull data from one external source (and optionally write back a
  declared action). No UI, no HTTP routes, no direct store or credential access.
- **Processors / AI backends** — core code asks the questions; backends run the
  prompts on existing harnesses or model APIs.
- **App** — Swift. Renders the server's sections, reads the latest values, shows when
  they were fetched, and uploads phone-only data.

## Connectors

A connector turns one external source into normalized values. It is polled by the
server on a schedule, gets an HTTP client that injects the account's credential and
enforces a host allowlist, and keeps no store access. Connectors may also declare
**actions** (write-back into the external system), see below.

### Implementation paths

| Source | Fetch path | Why |
|---|---|---|
| AI usage: OpenRouter, Claude | **native Rust connector** (Claude via Claude Code) | no MCP exists; numbers must be fetched deterministically |
| AI usage: Codex | **native Rust HTTP connector** (OAuth login + `GET /backend-api/wham/usage`; optional LiteLLM `/user/daily/activity` for history traffic counts) | own ChatGPT login, never another tool's auth file; limits come from the usage endpoint, traffic counts from LiteLLM |
| Home Assistant (car, solar) — later slice | **native Rust HTTP connector** | car and solar arrive together; car must not be tied to HA |
| Mail, documents, calendar | **MCP client** of existing MCP servers | reuses maintained integrations; `mark_read` is a tool call |
| Notes (Hermes) | **MCP client** | Hermes already speaks MCP |
| Finance, monitoring, news feeds | **native Rust HTTP connector** | no MCP exists |
| Classification, summaries, importance, ranking | not a connector — `AiBackend` | the only place a model belongs |

**MCP client connector** (`McpConnector`): a configuration entry + small mapping code —
MCP endpoint (streamable HTTP), the tool that lists items for the kind, the tool that
performs an action, and a mapping from the tool's output to a core item kind. MCP tools
are designed for agent context, so an MCP server may need a tool added or output
adjusted to expose stable ids, full bodies and cursors.

**Native Rust connector**: implements the trait directly. If many connectors end up
"GET url, map JSON", add a `RestSource` builder to the SDK — code, not a config format.

### Why not "an agent runs the routine and pushes into the server"

Rejected as the default for fetched data:

- **Numbers must not pass through a model.** An LLM work belongs after collection.
- **Silent failure.** A missed agent cron leaves data stale with nobody flagging it;
  the server has per-source heartbeat/staleness instead.
- **Two owners everywhere.** One source, one fetch owner.
- **Write-back latency.** Tapping a mail to mark it read is a direct tool/API call.

If a source genuinely can only be reached by an agent routine, it becomes a validated
ingest endpoint with an expected interval and a heartbeat so staleness is visible.
Last resort, not the pattern.

### Home Assistant connector

Car and solar come from Home Assistant, read only. Instances (name, URL, token) are
configuration; each is its own activation with its own status. Which entity fills which role
is mapped per instance in the app, so nothing about an installation is in the code.

- Transport (`connectors/src/ha/client.rs`): `GET /api/states` every snapshot interval, and
  the WebSocket API only for `recorder/statistics_during_period`. No services, no writes.
- The car and solar kinds (`CarStatus`, `SolarStatus` in `connector-sdk`) are separate from
  the transport: a direct car connector can fill `GET /v1/car` without changing the app or
  the API.
- Each value carries its own state: `ok`, `stale` (a sensor not reported for
  `LIOS_HA_SENSOR_STALE_SECS`; locks, contacts, charging state and trackers are not aged,
  they need not report while unchanged), `failed` (missing, `unavailable`, `unknown`, wrong
  unit) or `not_configured`. Never 0 for missing.
- Storage: `home_snapshots` is append-only, one row per instance and attempt.
  `daily_values` holds solar kWh, charged kWh and odometer per day in `LIOS_TZ`.
- Backfill: the statistics are asked by month for the first month with data, then read
  hourly in 31-day pages and summed into local days. A marker per instance and metric
  remembers the last finished day; another entity starts over.

### AI usage connectors (slice 1)

| Provider | Endpoint | Notes |
|---|---|---|
| OpenRouter | `GET https://openrouter.ai/api/v1/credits`, `GET .../api/v1/key`, `GET .../api/v1/activity` | normal API key for credits/key; management key (`OPENROUTER_MANAGEMENT_KEY`) only for `/activity`. Credits: `total_credits`, `total_usage` → prepaid balance. Key: `limit`, `limit_remaining`, `limit_reset`, `usage_daily` (today). Account spend today is derived from the difference of `total_usage` between snapshots; shown as approximate with the baseline time when there is no snapshot at the period boundary. `/activity` rows (date, model, endpoint_id, requests, prompt_tokens, completion_tokens, usage) cover the last 30 completed UTC days (today excluded); requests are summed per day and upserted into the per-day history so month/year recap keeps days that drop out of the window. Week = last 7 completed UTC days, month = current UTC calendar month (marked incomplete if the month's first days are missing). Without the management key or on 401/403 the request counts show "needs management key", never 0; the other values keep working. |
| Claude | `claude auth status`, `claude -p /usage` (unmodified Claude Code on the server) | Login is Claude Code's own (`claude auth login`, started from the app; the browser code is pasted back). Lios never reads, stores or refreshes Claude tokens: Anthropic's terms do not allow other apps to offer Claude.ai login or hold its session tokens, so the direct `/api/oauth/usage` call is not used. `/usage` is text: `Current session` / `Current week` lines with used percentage and reset time (run with `TZ=UTC`); no readable line is a parse failure, never 0%. No extra-usage spend. |
| Codex | `GET https://chatgpt.com/backend-api/wham/usage` | Lios' own ChatGPT login via the device-code flow (`auth.openai.com`: usercode → browser approval → code → tokens); refresh at `/oauth/token`, rotating refresh tokens written atomically. Tokens live in `/data/codex-auth.json` (0600), never in the history DB, logs or API. `rate_limit.primary_window` / `secondary_window`: `used_percent`, `reset_at`, `limit_window_seconds` (labels by duration: 5-hour / weekly); `plan_type`; windows missing from the payload are omitted, a payload without readable windows is a parse error, never 0% or 100%. The app shows `100 - used_percent` available, reset times and plan; request/token counts are not shown. Rejected login/refresh clears the tokens and reports `not_connected`; last good values stay visible under the stale rules. Completing the device-code connect stores a fresh snapshot before the poll endpoint answers `connected`. |
| Codex traffic counts (history only) | `GET {LITELLM_BASE_URL}/user/daily/activity?start_date=..&end_date=..&page=N` | optional, with `LITELLM_API_KEY`; numbers live in `results[].breakdown.models.<name>.metrics` (`api_requests`, `total_tokens`, ...); a `chatgpt/*` entry without readable metrics is a parse failure, never 0. Paginated via `metadata {page, total_pages, has_more}`; fetches the last 30 days and stores per-day requests/tokens per snapshot for the recap. LiteLLM's dates are UTC. Only traffic routed through LiteLLM is counted. 401/403 are stored as a failed snapshot naming the endpoint. The daily series is recorded as supplementary history on Codex `not_connected` and `failed` attempts too, including missing/rejected login and usage-endpoint failures; those snapshots carry no plan or windows. |

Every source in the API carries a status so the app never renders missing data as zero:

- `ok` — fetched within the staleness window (default 30 min, 2× the 15 min schedule)
- `stale` — last successful snapshot is older than the window
- `failed` — last attempt failed; last good values are still included with their own
  `fetched_at`, plus `error` and `last_attempt_at`
- `not_connected` — the connector has no credentials or its login was rejected (e.g.
  Claude, Codex before connecting); any last good values are kept under the normal
  stale rules and missing values are never shown as 0% or 100%
- `pending` — no attempt recorded yet

### T3 usage and LiteLLM aliases

Developer machines push T3 Code token totals to `POST /v1/t3-usage`; T3 prices them from
LiteLLM's public price file, which has no entry for our own LiteLLM aliases. For a
`litellm/<alias>` bucket that T3 left wholly unpriced, the server estimates the cost at
upload time from `GET {LITELLM_BASE_URL}/model/info`, with a key that may call nothing else
(`LIOS_LITELLM_PRICING_KEY`). The address comes from the server environment only, so the key
is never sent to an address set in the app.

`uncached input × input + cached input × cache read + cache creation × cache creation +
output × output`; a missing cache rate falls back to the input rate. Reasoning tokens are
part of output tokens (T3's `unpricedTokens` is exactly the sum of the other four) and are
not priced again.

The rates are cached for one hour, since an alias's upstream model and rates are rewritten
daily. No rates (no input or output rate, unknown alias, request failed) means unpriced; old
rates are not reused. The estimate is stored beside T3's own `cost_usd` and
`unpriced_tokens`, and the API marks it `litellm_estimated`. Each upload replaces its day
range, so those days are repriced with the rates of that moment, or lose their estimate if
LiteLLM is unreachable until the next upload.

**Spend of auto routers.** A router such as `auto-cloud` has no rates, but LiteLLM logs what
it cost. For an alias that `/model/info` answered without rates, the server reads
`/user/daily/activity` (env `LITELLM_API_KEY` and `LITELLM_BASE_URL`) and sums
`breakdown.model_groups.<alias>.api_key_breakdown.<hash>.metrics.spend` over the keys that
`LIOS_LITELLM_SPEND_KEYS` lists for the uploading machine. That is an actual cost, stored in
its own column and marked `litellm_spend`. A missing day, group or key, an unreadable figure
or a failed request leaves the bucket unpriced; a figure of 0 prices it at 0. The spend of a
day and alias is split over the upload's buckets by tokens, after taking off what T3 or
Hermes already reported for it, so it is counted once per upload.

Limits: the figure covers all use of the key, also outside T3 and Hermes. T3 and Hermes
uploads are priced apart, so one machine using one key for both is counted twice. A Hermes
session counts on its last day, while LiteLLM spreads its spend over the days it ran, so the
spend of earlier days shows only if Hermes has a bucket for that alias on them.

### Hermes Agent usage

Hermes hosts push `session_model_usage` totals to `POST /v1/hermes-usage`. It is a slice of
its own (route, upload token, tables), so T3 and Hermes can never replace each other's rows.
Summing and the response shape are shared with T3.

**Day.** Hermes keeps one running total per session, model, provider and task, with
`first_seen` and `last_seen`. The whole row counts on the UTC day of `last_seen`. This needs
no state on the host and re-uploads are stable, because an upload replaces its day range.

**Window.** The collector uploads 30 days, the app's longest period. A session that is used
again moves to a new day, and the upload replaces the day it left. A day older than the
window keeps its copy, but no period shows it. With a 7-day window, a session resumed after
a little over 6 days was counted twice. The same still holds for a shorter `--days`. Each
upload also reprices all 30 days, so while LiteLLM is unreachable every period loses its
estimates until the next upload.

**Total with T3.** The app adds T3 and Hermes and assumes they do not overlap. They would if
one host reported both and Hermes ran a tool whose logs T3 reads, such as the Claude Code
CLI. Hermes's own API calls are not in those logs.

**Sessions.** Every usage row counts, also of archived or hidden sessions: the tokens were
spent. The `sessions` table is not read. A session that Hermes deletes leaves the totals of
the days still in the upload window.

**Tokens.** As Hermes normalizes them: `input_tokens` excludes both cache counts, and
`output_tokens` includes the reasoning tokens.

**Cost.** Hermes writes 0.0 for a model it cannot price. A bucket's cost is trusted when
`cost_status` and `cost_source` are both set and neither is `unknown` or `none`;
per row the collector keeps `actual_cost_usd` in place of `estimated_cost_usd`, and zero
means a free model. All
other buckets are priced by model name (with or without `litellm/`) from `/model/info`, as
for T3; without rates a model run through LiteLLM is priced from its spend (see above), and
anything else is unpriced. The collector keeps buckets with different
status and source apart, so trusted and untrusted rows of one model never mix. Within one
Hermes row the status is that of its last call, so a row that was only partly priced by
Hermes is taken as Hermes reports it.

### Trait and layout

```
lios/                    (Cargo workspace)
  crates/connector-sdk/  Connector trait, values, errors, HTTP helper
  crates/connectors/     openrouter, claude, litellm-codex, (later: mcp, homeassistant, ...)
  crates/server/         store, scheduler, API
  app/ios/               SwiftUI app
  k8s/                   generic manifests (no public Ingress)
```

```rust
#[async_trait]
pub trait Connector: Send + Sync {
    fn id(&self) -> &'static str;                    // "openrouter"
    fn provider(&self) -> &'static str;              // "openrouter" | "claude" | "codex"
    fn connection(&self) -> ConnectionStatus;        // Ready | NotConnected(detail)
    async fn fetch(&self, http: &reqwest::Client, now: DateTime<Utc>)
        -> Result<ProviderValues, ConnectorError>;
}
```

`fetch` is read-only and idempotent. The server records every attempt in the history;
one attempt never overwrites another. Credentials come from environment/secret
configuration in the server, never from connector code, and are never logged.

Boundary rule: connectors depend only on `connector-sdk`, never on `server`. That
leaves the door open for a future out-of-process runtime behind the same trait.

### Actions (write-back)

Only one action in v1: marking mail as read. The app writes user state locally; the
core enqueues the action; the connector's `perform` executes it (MCP tool call) with
retry/backoff; the item records `pending` / `done` / `failed` so the app can show
"not yet written back". User state is core-owned.

### Who owns what

| Concern | Owner |
|---|---|
| Login/API keys/tokens | server configuration / secret store, overridable in the app (server-side settings file, mode 0600, secrets write-only). Connectors never see secrets from disk. |
| Connector on/off | app Settings → Connectors, stored in the same file; applies without a restart. Every data source is listed there with its area, including phone uploads (Apple Health) |
| Scheduling, retries, timeouts | core scheduler (15 min, per-connector cap) |
| Outbound HTTP | host-proxied: credential injection, allowlist |
| Storage, dedup, history | core store; history is append-only |
| Cursors, ETags | connector KV (small, not a data store) |
| Item schema | core; connectors produce core kinds |
| User state (read, dismissed, pinned) | core; connectors never write it |
| Classification, summaries | core processors (AI), stored as derived data |

## Data model

Item kinds owned by the core. Connectors produce these; the app renders them.

| Kind | Key fields | Feeds |
|---|---|---|
| `ai.usage` | provider, windows (label, used/remaining, reset), balance, spend, requests/tokens | AI usage |
| `car.status` | battery, range, charging, locked/open, location | Car |
| `solar.production` | current production, unit | Solar |
| `finance.balance` | institution, label, value, currency, as_of | Finance |
| `health.measurement` | metric (`weight`), value, unit, measured_at | Health |
| `infra.status` | target, state, summary, checked_at | Monitoring |
| `mail.message` | subject, from, received_at, snippet, bucket | Mail |
| `calendar.event` | title, start, end, all_day, location | Calendar |
| `document` | title, source, added_at, url | Documents |
| `news.article` | title, source, url, published_at | News |

Common envelope: `id`, `kind`, `connector`, `account`, `external_id`, `observed_at`,
`payload` (JSON validated against the kind's schema).

Three layers on an item:

- **Collected** — envelope + payload, written only by connectors.
- **Derived** — processor output: `bucket` (important / actionable / fyi /
  newsletter), `summary`, `model`, `derived_at`. Recomputable.
- **User state** — `read_at`, `dismissed_at`, action outcomes. Core-owned.

Unknown kinds are not an error: the app falls back to a generic view.

## History store and recap

- The server stores data locally in SQLite on a persistent volume. History is
  **append-only**: snapshot rows are inserted on every attempt and database triggers
  reject `UPDATE` and `DELETE`, so values are kept, never overwritten.
- History is collected from the first release of each connector, not added when the
  recap is built. Daily values (balances, weight, solar production, usage and spend,
  counts) are kept permanently.
- The AI usage slice stores every fetch attempt (outcome, error, normalized values,
  timestamp). Derived spend per day/month is computed from `total_usage` at snapshot
  boundaries, with the baseline timestamp and an `approximate` flag returned. Day and
  month boundaries use the server timezone from `LIOS_TZ` (IANA name, default UTC);
  provider reset times are left as the provider reports them.
- OpenRouter per-day request/token counts come from `/activity` (last 30 completed UTC
  days) and are upserted into a per-day table (latest reading of a date wins, older
  dates stay when they drop out of the 30-day window). Weekly/monthly request sums and
  the incomplete-month flag are derived from that table at query time.
- Codex per-day request/token counts are stored in each snapshot for the last 30
  days. At query time the dates are merged across snapshots with the latest reading
  of each date winning (older dates from earlier snapshots are kept); snapshot rows
  stay append-only and are never rewritten. LiteLLM's dates are UTC and are kept as
  the provider reports them; "today" and the "last 7 days" summary use `LIOS_TZ`.
- The recap (per month and per year) reads this history:

| Area | Shows | Stored for it |
|---|---|---|
| Money | net worth, investment gain/loss, AI spend | daily balances, investment values, spend |
| Health and energy | weight trend, solar production | weight measurements, daily production |
| Car | distance driven, charging | daily odometer reading, charging sessions or energy |
| Activity | mails, documents, events counted | daily counts per category (counts, not content) |

- The database file on the persistent volume is what backup/restore covers.

### Recap (`recap.rs`)

`GET /v1/recap?period=month|year&value=2026-12|2026` computes one period on demand from the
tables above; nothing new is stored. Without `value` it is the current period. Days, months and
years are those of `LIOS_TZ`. The current period runs through today (`so_far`, `through`);
a later one is refused. `history.earliest` is the first day with anything stored, and
`previous` / `next` are `null` where the app has to stop.

Every item has a `state` (`ok`, `partial`, `no_data`) and a `reason` when not `ok`; a value
that was never stored is `null`, never 0.

| Item | From | Rule |
|---|---|---|
| AI spend | OpenRouter `total_usage` in `snapshots` | last reading of the period less the last one before it (else the first inside); `approximate` with both reading times, as in the AI usage view |
| Net worth, investments | — | `no_data` until there is a finance connector |
| Weight | `health_measurements` | first and last weigh-in day of the period and their difference |
| Steps, sleep | `health_measurements` | total and daily average; average night, by the day it ends |
| Solar, charged | `daily_values` | sum over all sources; `partial` when days are missing |
| Distance | `daily_values` odometer | last reading less the one before the period, per car |
| Mail | `mail_items` | count by bucket, by the day first seen |
| Documents | `documents_daily` | new and needing action |
| Calendar | `calendar_daily` | events per source; not added up, as sources often share events |
| News, infrastructure | `news_items`, `infra_daily` | new articles; days with a warning or failure |

An item is also `partial` when a source that is switched on is missing: a mail account or feed
whose last read is older than the period's end or that was never read, or a Home Assistant
instance, calendar or infrastructure source that recorded before the period and not in it. A
source switched off no longer counts. A new mail account's first sync reaches back 7 days; that
mail counts in the month it was first seen.

Mail, documents and news cannot tell an empty period from one that was not read, so a period
without rows is `no_data`. They are `partial` when recording began inside the period or the
last successful read is older than its end; an outage in the middle is not detected. No query
reads subjects, titles, senders or text. Turning Apple Health off hides its figures here too.
- The server exposes history for the app and future recap, e.g.
  `GET /v1/ai-usage/history?provider=…&limit=…`.

## Phone-only data (app upload)

Apple Health and weight exist only on the phone, so the app uploads them:

- `POST /v1/uploads/{kind}` with a bearer token and a batch of measurements keyed by
  a stable client id (e.g. HealthKit sample UUID), so re-uploads are idempotent
  (upsert keyed by `(kind, client_id)`) and duplicates are ignored. Health uploads also
  carry `deleted_ids`, removing samples deleted in Apple Health; measurements, deletions
  and the upload timestamp are applied in one transaction. Currently `kind` is `health`,
  metric `weight` in `kg`, at most 5000 measurements and 5000 deleted ids per request.
- The app uses `HKAnchoredObjectQuery` and persists its HealthKit anchor locally, so
  newly added, back-dated and deleted samples are all picked up. The anchor is saved
  only after the server accepted every batch of the query (an upload failure re-queries
  from the old anchor and re-sends idempotently) and is reset when the server URL
  changes, which triggers a full backfill. Opening the app always triggers a catch-up.
- A one-time backfill of past history uses the same endpoint.
- Uploads cannot be relied on to run in the background; the server therefore treats
  health data as fresh when the app recently uploaded and stale otherwise.
- The server stores measurements in `health_measurements` and the last accepted upload
  per kind in `uploads`; both live in the SQLite file covered by backup/restore.
- `GET /v1/health/latest` returns the latest weight, changes for today / 7 days /
  30 days / longer, the last 30 days of daily values, and status `pending`, `ok` or
  `stale`. Missing values are `null`, never 0.

### Sleep score

Apple's Sleep Score has no HealthKit API, so Lios computes its own for every night
(`sleep.nights[].score`, `sleep.last_night.score`, 0 to 100) from the uploaded asleep
samples. Each part is scaled from 0 to 1 and weighted:

| Part | Weight | Full marks | Zero |
|---|---|---|---|
| Time asleep | 60 | 7 to 9 h | 4 h or less, 13 h or more (linear in between) |
| Continuity: minutes between falling asleep and waking up that no sample covers | 20 | 10 min or less | 70 min or more |
| Deep share of the minutes with a stage | 10 | 13 % or more | 0 % |
| REM share of the minutes with a stage | 10 | 20 % or more | 0 % |

The score is the weighted sum, rounded. A night without any stage sample (core, deep, REM)
uses time asleep and continuity only, scaled up to 100. Under 3 h asleep, `score` is `null`;
a night without asleep samples does not exist. "Asleep" means any of the four asleep
categories: an Apple Watch records stages instead of the unspecified `sleep_asleep`.

Limits of the continuity part: awake samples are not uploaded, so only gaps are seen. A
second source that reports one unbroken stretch (for example the iPhone next to a Watch)
hides them. A gap of more than 90 minutes splits a sleep. The longest part per wake-up
date is kept, so parts ending on different dates (for example 20:00–23:00 and
01:00–06:00) become two nights.

### What the Health tab shows

The Apple Health connector page (Settings → Connectors) has a switch each for weight, sleep and steps, all on by default. They are
kept on the phone (`UserDefaults`) and only change the display: uploads, the server and the
Daily tab are unaffected. The server picks the headline from all data, so the app leaves out
a headline about a hidden section instead of choosing another one.

## API

HTTPS/JSON, reached over VPN/LAN only, authenticated with a bearer token from the
server's environment (`LIOS_APP_TOKEN`). Every request except `/healthz` needs
`Authorization: Bearer <token>`.

- `GET /healthz`
- `GET /v1/connectors`, `PUT /v1/connectors/{id}`, `POST /v1/connectors/{id}/disconnect`
  — list, turn on/off, change and sign out connectors. Disabled connectors are not
  fetched and are omitted from `/v1/ai-usage/latest`.
- `GET /v1/ai-usage/latest` — for every provider: `status`, `fetched_at`,
  `last_attempt_at`, `error`, `values` (windows, balance, spend, per-day series),
  `derived` (OpenRouter account spend today/month with baseline and approximate flag
  using `LIOS_TZ`; Codex merged `daily`, `today` and `last_7_days`).
- `GET /v1/ai-usage/history?provider=…&limit=…` — append-only snapshot history.
- `POST /v1/codex/connect` and `GET /v1/codex/connect/{flow_id}` — authenticated
  device-code login flow; responses carry the verification URL/user code and poll
  status only, never tokens.
- `POST /v1/uploads/health` and `GET /v1/health/latest` — phone health uploads and
  the Health tab payload (latest weight, changes today/7/30 days/longer, 30-day
  trend, `pending`/`ok`/`stale`).
- `GET /v1/mail`, `POST /v1/mail/opened`, `POST /v1/mail/read`, `POST /v1/mail/bucket`
  — see Mail below.
- `GET /v1/documents`, `POST /v1/documents/seen` — see Documents below.
- `GET /v1/infrastructure` — see Infrastructure below.
- `GET /v1/recap` — see Recap above.
- `GET /v1/car`, `GET /v1/solar` — see the Home Assistant connector above.
- `GET /v1/news`, `POST /v1/news/seen`, `POST /v1/news/rerank` — see News below; the prompt and
  feed list are read and written through `/v1/connectors/news`.
- Later slices: `GET /v1/items?kind=…`, `POST /v1/items/{id}/read`, actions.

The app shows `fetched_at` (when the values were fetched), `generated_at`, and turns a
source visibly stale or failed instead of showing zero or hiding it.

## Mail

Built ahead of the generic item model: mail has its own tables (`mail_items`, `mail_sync`,
`mail_corrections`, `mail_screen`), updated in place, not the append-only history. The MCP
client is in the connector crate and can call tools only from there; the server core does the
sync and classification. Classification goes straight to one local model through LiteLLM
with fallbacks disabled; there is no `AiBackend` trait yet.

- The `date` mail-server field is the sender's `Date` header, while `since`/`before` filter on
  the provider's INTERNALDATE. So the cursor is the end of the last fully stored time window,
  re-read with 24 h overlap; windows over 1000 mails are halved.
- "New" means first stored after the Mail screen was last opened.
- Mark-read requests are sent at the next sync, not at once. A failed or unclear result is
  `failed` until the owner asks again.
- Local models are a named list of their own (`/v1/models`, name, model and key); Mail and News
  each choose one. One LiteLLM address for all, from the server environment only.
- Mail is configured through the connector registry (`mail`), accounts included; the
  classification address comes from the server environment only. A settings change syncs at once.
- A correction is stored per sender address and added to the prompt for later mail.

## Documents

Own tables: `documents` (what is listed), `documents_known` (ids, so a document is new once),
`documents_sync` (cursor and status) and `documents_daily` (counts for the recap). The
Paperless MCP client is `paperless.rs` in the connector crate and calls only
`list_documents` and `get_document_content`.

- The server's list tool has no filter for the time added, so Lios pages newest first down to
  its cursor, with 24 h overlap. The first read is the baseline and reads only that overlap. A read of more than one page is
  done twice, so that a deletion while paging skips nothing.
- The cursor moves only after a complete read.
- "New" means added after the baseline and not yet opened.
- Classification goes to one local model through LiteLLM with fallbacks disabled, apart from
  reading. The prompt's hash and the model are stored with each verdict.

## Calendar

Requirements show today and tomorrow; the owner chose three first-party connectors: the
iPhone's calendars (uploaded, like Apple Health), CalDAV (native Rust, `caldav.rs`) and a
calendar MCP server. The first two are built; the MCP one follows once its server is known.

- All sources deliver `CalendarEvent` and replace their own rows as a whole. A failed read
  keeps the last events and says so. One unreadable CalDAV calendar is named; the others are
  still shown.
- Recurrence is expanded by Lios (`calendar.rs`), not by the CalDAV server.
- Times without a zone, and zone names that are not IANA names, are read in `LIOS_TZ`.
- `calendar_daily` keeps counts per day for the recap, never content.

## News

Own tables like mail: `news_items` (what is listed, with verdict, score, reason, prompt version
and model), `news_seen` (GUID and canonical-link keys, never cleared, so an article is new once)
and `news_feeds` (validators, baseline, last error). The reader is native Rust in the connector
crate (`news.rs`); the server core syncs and ranks.

- A feed's first read is its baseline. Removing a feed drops its state, so adding it again
  baselines again.
- Ranking goes to one local model through LiteLLM with fallbacks disabled, apart from fetching,
  so a slow or failing model never holds feeds back. Requirements allow cloud models for news;
  the owner chose local.
- An answer counts per item: exactly one well-formed verdict for its id. The rest stays unjudged
  and is retried, behind items that have not failed.
- The prompt's hash is its version. Re-rank is the owner's request, never automatic.
- Canonical links ignore the fragment, so a feed whose entries differ only by anchor lists
  only one of them.

## Infrastructure

Five first-party connectors (`connectors/src/infra/`), one per source, built on one output:
`InfraFinding` (source, kind, name, severity, detail, since, observed_at). The server polls
each in its own loop (`infra.rs`), so none waits for another. All requests are `GET`, redirects
are not followed where a token is sent, and errors never hold an address, token or body.

- `infra_state` keeps the last findings per source, replaced at each poll; `infra_daily` keeps
  the day's highest failed and warning counts for the recap.
- A read that misses a part (a refused or failed request, an empty inventory, a token without
  the rights to see it) is `failed`, and the earlier problems of the affected kinds stay listed.
  Proxmox and PBS answer a token without rights with empty lists, so its permissions are read too.
- A finding's `since` comes from the source, else from when Lios first saw the problem.
- A failed Kubernetes pod of a Job is left out once it is older than `failed_job_pod_hours`
  (default 24): it is history, and a Job that keeps failing makes new pods.
- PBS backup groups named in the `exclude` setting (those of deleted guests, say) produce no
  finding.
- Healthy findings are served only from a source whose status is `ok`.

## AI: processors and backends

No custom agent harness. Lios sends one schema-constrained request and consumes a
validated JSON answer.

- **Processors**: `mail.classify`, `mail.summarize`, `news.summarize`, `news.rank`;
  output is derived data; they batch.
- **AI backends**:

```rust
#[async_trait]
pub trait AiBackend: Send + Sync {
    fn id(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    async fn complete(&self, req: &AiRequest) -> Result<AiResponse, AiError>;
}
```

Backends in order of arrival: Hermes, then CLI harnesses (`claude-code`, `codex`,
`opencode`) in an empty working directory, then an OpenAI-compatible HTTP adapter for
local and cloud models. Routing is configuration per task; mail, documents and finance
never route to a cloud model. News may.

## Server components

- **store** — append-only snapshot/history in SQLite on a persistent volume.
- **scheduler** — snapshots every 15 minutes (configurable), records failures, flags
  stale sources.
- **configuration** — environment variables (no secret values in the image or repo):
  bearer token, provider keys, LiteLLM base URL/key, Codex token file path, bind
  address, DB path, intervals.
- **API** — JSON endpoints for the app, bearer-token authenticated.
- No push component: there is no APNs integration.

## Open questions

From requirements.md, still open:

1. Is automatic access possible for each bank and broker? Not checked.
2. May calendar data leave the home? Assumed local only until decided.
3. News sources.
4. How the app authenticates to the server inside the VPN — this slice uses a bearer
   token from env; whether to add per-device tokens or mTLS later is open.
5. Whether stale mail/calendar data is acceptable while an MCP server or Hermes is down.
6. Mail ids are IMAP UIDs: a mailbox whose UIDVALIDITY changes would reuse them.
7. Hermes transport: HTTP API from the container or CLI/host bridge.
8. Claude usage is read from `/usage` text, which a Claude Code update may change.
