# Lios — Design

Status: draft, 2026-12-26. Architecture: what the server is, what connectors and AI
backends are, and what the mobile app does.

## Product context

The app has these sections, all fed from a self-hosted backend server:

| Section    | Data                                                                                      | Likely source                                   |
|------------|-------------------------------------------------------------------------------------------|-------------------------------------------------|
| Daily      | important calendar events, important mail, new Paperless documents, OpenRouter / Codex / Claude usage and balance | calendar, mail, document archive, provider APIs, local CLI logs |
| Finance    | cash and investment values with a trend                                                  | banks and brokers                   |
| Health     | weight, absolute value and trend                                                          | Apple Health                                     |
| News       | AI-personalized feed, summarized articles, read flags, send to bookmarks, auto-pruning      | news feeds + LLM + bookmark service                      |
| Monitoring | infrastructure status                                                                     | infrastructure, energy, vehicle                        |
| Voice      | button into a voice assistant                                                     | voice assistant                            |

All data is pre-processed on the backend server and pushed to the phone.

That fixes the split. The server is where collection, normalization, AI
processing and state live; the app displays a snapshot and receives pushes.

## Architecture at a glance

```
  external sources            home server (Rust, container)                 iPhone (Swift)
  ─────────────────           ─────────────────────────────                 ───────────────
  Gmail, Calendar   ──┐       ┌──────────────────────────┐
  Paperless         ──┤ MCP   │ connectors              │
  OpenRouter/Claude ──┤ HTTP  │  MCP client / Rust HTTP  │
  Banks, brokers    ──┼──────▶│  sync + actions          │
  Infrastructure    ──┤       ├──────────────────────────┤   HTTPS/JSON    ┌─────────────┐
  Apple Health      ──┘       │ store: items, state      │◀───────────────▶│ generic app │
                              │ scheduler, vault         │   APNs push     │ (renders by │
  local MCP / Hermes ◀────────│ processors ─▶ AI backends│────────────────▶│  item kind) │
                              │ API for the app          │                 └─────────────┘
                              └──────────────────────────┘
                                   │
                                   ▼
                         hermes, claude-code, codex,
                         opencode, local/cloud models
```

- **Server** — Rust, runs as a container on the home server. Owns storage, scheduling,
  credentials, processing, push and the API the app talks to.
- **Connectors** — pull data from one external source (and optionally write back an
  action). No UI, no HTTP routes, no direct store or credential access.
- **Processors / AI backends** — core code asks the questions; backends run the prompts
  on existing harnesses or model APIs.
- **App** — Swift, generic. It knows the server's item kinds, not the connectors; it
  renders items by kind and falls back to a generic view for unknown kinds.

## Connectors

A connector turns one external source into a stream of upserts and deletes in the
server's item model. It is polled by the server on a schedule, gets an opaque per-account
cursor for incremental syncs, and is stateless between runs apart from a small key/value
scratch area. Connectors may also declare **actions** (write-back into the external
system), see below.

First party only: no third-party connectors are planned, so there is no sandboxed plugin
runtime (no WASM, no manifest interpreter). Connectors are Rust code in the server
workspace, with two implementations behind one trait.

### Two implementations

| Source | Fetch path | Why |
|---|---|---|
| Mail, documents, calendar | **MCP client** of existing MCP servers | reuses maintained integrations; `mark_read` is a tool call |
| Hermes integration (notes) | **MCP client** | Hermes already speaks MCP |
| AI usage (OpenRouter/Claude/Codex), finance, monitoring, news feeds | **native Rust HTTP connector** | no MCP exists; numbers must be fetched deterministically |
| Classification, summaries, importance, ranking | not a connector — `AiBackend` | the only place a model belongs |

**MCP client connector** (`McpConnector`): a configuration entry + small mapping code —
MCP endpoint (streamable HTTP), the tool that lists items for the kind, the tool that
performs an action, and a mapping from the tool's output to a core item kind. The core
schedules it, validates and stores results, and checks for staleness like any other
connector. Caveat: MCP tools are designed for agent context (pagination, truncation and
fields vary per server), so an MCP server may need a tool added or output adjusted to
expose stable message ids, full bodies and cursors — that is an MCP-server change, not a
new connector.

**Rust HTTP connector**: implements the trait directly.

### Why not "Hermes agent runs the routine and pushes into the server"

Rejected as the default for fetched data:

- **Numbers must not pass through a model.** A finance balance or usage limit pulled by
  an agent and forwarded as JSON is data a model has touched for no reason. LLM work
  belongs after collection (classification, summaries).
- **Silent failure.** A missed agent cron leaves data stale with nobody flagging it; the
  server would need a validated ingest API plus per-source heartbeat/expected interval to
  show staleness — a subsystem Hermes does not give you.
- **Two owners everywhere.** Hermes cron and the Lios scheduler, two credential stores,
  two retry policies. One source, one fetch owner.
- **Write-back in the agent path.** Tap a mail → mark read → an agent turn → tools is
  minutes of latency and LLM flakiness on a click. Direct tool/API call only.

If a source genuinely can only be reached by an agent routine, it becomes a **push
connector**: a validated ingest endpoint (`POST /v1/ingest/{connector}` with kind schema),
an expected interval, and a heartbeat, so staleness is visible. Last resort, not the
pattern.

### Trait and layout

```
lios/                    (Cargo workspace)
  crates/core/           store, scheduler, vault, API, push, processors
  crates/connector-sdk/  Connector trait, SyncCtx, item types, helpers
  crates/connectors/     mcp (config-driven), openrouter, claude, codex,
                         finance, infrastructure, ...
```

```rust
#[async_trait]
pub trait Connector: Send + Sync {
    fn id(&self) -> &'static str;
    fn kinds(&self) -> &'static [&'static str];      // e.g. ["mail.message"]
    fn auth(&self) -> &'static [AuthSpec];           // what accounts need
    fn default_schedule(&self) -> Duration;
    fn actions(&self) -> &'static [ActionSpec];      // e.g. ["mail.mark_read"]

    async fn sync(&self, ctx: &SyncCtx, account: &Account, cursor: Option<&str>)
        -> Result<SyncOutput, SyncError>;

    async fn perform(&self, ctx: &SyncCtx, account: &Account, action: &ActionRequest)
        -> Result<ActionOutput, ActionError>;
}
```

`SyncCtx` is the host surface: an HTTP client that injects the account's credential,
enforces a declared host allowlist and rate limit; per-account KV for cursors/ETags;
`now`; logger. Credentials live in the core vault, never in connector code or logs.

Boundary rule: connectors depend only on `connector-sdk`, never on `core`. The SDK exposes
serializable data and named host capabilities only, which also leaves the door open for a
future out-of-process runtime behind the same trait.

Core owns scheduling, retries, timeouts. `sync` is idempotent: upserts/deletes keyed by
`(connector, account, kind, external_id)`. If many connectors end up "GET url, map JSON",
add a `RestSource` builder to the SDK — code, not a config format.

### Actions (write-back)

Some interactions must reach the outside world: reading a mail marks it read in Gmail;
sending an article to a bookmark service; dismissing. Flow:

1. The app writes **user state** locally (read, dismissed) — local state is the source of
   truth and applies immediately.
2. If the item's connector declares the matching action, the core enqueues it.
3. The connector's `perform` executes it (MCP tool call or HTTP), with retry/backoff.
4. The item records the outcome (`pending` / `done` / `failed`) so the app can show
   "not yet written back" when the external system is unreachable.

Connectors read item data and perform declared actions; user state is core-owned.

### Who owns what

| Concern                       | Owner                                                     |
|-------------------------------|-----------------------------------------------------------|
| OAuth flows, API keys, tokens | core vault. Connectors never see secrets.                 |
| Scheduling, retries, timeouts | core scheduler (fixed min interval, per-connector caps)   |
| Outbound HTTP                 | host-proxied: credential injection, allowlist, rate limit |
| Storage, dedup, history       | core store, keyed by `(connector, account, kind, external_id)` |
| Cursors, ETags                | connector KV (small, size-limited, NOT a data store)      |
| Item schema                   | core; connectors produce core kinds                        |
| User state (read, dismissed, pinned, bookmark "sent") | core; connectors never write it |
| Classification, summaries     | core processors (AI), stored as derived data              |

## Data model

Item kinds owned by the core. Connectors produce these; the app renders them.

| Kind                | Key fields                                                 | Feeds             |
|---------------------|------------------------------------------------------------|-------------------|
| `mail.message`      | subject, from, received_at, snippet                        | Daily             |
| `calendar.event`    | title, start, end, all_day, location, calendar             | Daily             |
| `document`          | title, source (paperless), added_at, url                   | Daily             |
| `ai.usage`          | provider (`openrouter`/`claude`/`codex`), window, used, limit, balance_remaining | Daily |
| `finance.balance`   | institution, label, value, currency, as_of | Finance |
| `health.measurement`| metric (`weight`), value, unit, measured_at                | Health            |
| `infra.status`      | target, state, summary, checked_at | Monitoring |
| `news.article`      | title, source, url, published_at                           | News              |

Common envelope: `id`, `kind`, `connector`, `account`, `external_id`, `observed_at`,
`payload` (JSON validated against the kind's schema).

Three layers on an item:

- **Collected** — envelope + payload, written only by connectors.
- **Derived** — processor output attached to the item: `bucket`
  (`important` / `newsletter` / `fyi` / `actionable`), `summary`, `model`, `derived_at`.
  Recomputable, never written by connectors.
- **User state** — `read_at`, `dismissed_at`, action outcomes. Core-owned.

Unknown kinds are not an error: the app renders the envelope (title, time, payload
key-values) generically, so a new kind ships without an App Store release.

### Daily view as an aggregate

The Daily view does not list every new item. It groups unread items by derived bucket:

```
3 unseen newsletter · 1 important · 2 fyi · 4 events · 2 new documents
```

Tapping a bucket shows those items; opening one sets `read_at` immediately and enqueues
`mail.mark_read` on the connector, which marks it read in Gmail. Reading marks read both
locally and externally, asynchronously.

## AI: processors and backends

No custom agent harness. Lios sends one schema-constrained request and consumes a
validated JSON answer; the harness (or model API) does the rest.

- **Processors** are core code defining what to ask: `mail.classify`
  (bucket + confidence), `mail.summarize`, `news.summarize`, `news.rank`. They run after
  connector syncs and on demand; output is derived data. They batch (e.g. 50 mails in one
  request → JSON array out) to keep startup and token cost low.
- **AI backends** are thin adapters implementing the request/response contract:

```rust
#[async_trait]
pub trait AiBackend: Send + Sync {
    fn id(&self) -> &'static str;          // "hermes", "claude-code", "opencode", ...
    fn capabilities(&self) -> Capabilities; // structured output, context size
    async fn complete(&self, req: &AiRequest) -> Result<AiResponse, AiError>;
}
// AiRequest  { task, prompt, output_schema: JSONSchema } -> AiResponse { json, usage }
```

Backends, in order of arrival:

1. **Hermes** (first) — through a Hermes agent or its API (transport TBD, see open
   questions).
2. **claude-code**, **codex**, **opencode** — non-interactive CLI invocations
   (`claude -p --output-format json`, `codex exec`, `opencode run`) in an empty working
   directory with no tool/data access; all input comes in the prompt.
3. **openai-compatible** — one HTTP adapter covering local (Ollama/llama.cpp) and cloud
   (OpenRouter, Anthropic-compatible endpoints) via base URL + key.

Every request names a JSON Schema; the processor validates the reply and retries once on
malformed output. Routing is configuration per task (`mail.classify → hermes`,
`news.summarize → local`), so swapping backends never touches processors. Harnesses are
installed on the host while the server runs in a container — either the binary is in the
image or a small host bridge exposes harnesses over HTTP.

## Configuration (example)

Connector metadata lives in Rust / `McpConnector` config, not in a manifest format.
Accounts, schedules and AI task routing are configuration:

```toml
[connectors.gmail]
impl = "mcp"                   # MCP client connector
endpoint = "http://mcp-host:PORT/mcp"
tools = { sync = "list_messages", mark_read = "mark_read" }
schedule = "every 15m"
account = "personal"

[connectors.openrouter]
impl = "openrouter"            # native Rust connector
schedule = "every 15m"
account = "default"

[tasks.mail.classify]
backend = "hermes"

[tasks.mail.summarize]
backend = "local"
```

## Server components

- **store** — items, derived data, user state, actions queue, accounts; SQLite to start;
  daily snapshots for trend series (finance, health).
- **scheduler** — polls connectors, backoff on failures, runs processors after syncs,
  drains the action queue, flags stale sources.
- **vault** — OAuth tokens, API keys, MCP server credentials; only core and the
  host-proxied HTTP client touch it.
- **API** — HTTPS/JSON for the app: `GET /v1/items?kind=…&bucket=…&since=…`,
  `POST /v1/items/{id}/read`, `POST /v1/items/{id}/dismiss`, account setup, connector
  health.
- **push** — APNs. The transport (direct APNs from the server
  vs. a relay) is open.

## Open questions

To answer before requirements are frozen:

1. **Downtime coupling.** Is it acceptable that Lios mail/calendar/paperless data is
   stale while an MCP server or Hermes is down? This decides whether MCP-client fetching
   is adequate for Daily.
2. **MCP tool surface.** Does the `mail` MCP server expose message id, sender, subject,
   full body, and a mark-read tool, or only agent-summarized views? If the latter, the
   MCP server needs a tool added.
3. **Read semantics.** Mark read = direct tool call only, or occasionally agent
   judgment? (Proposed: direct only; judgment belongs to classification.)
4. **Hermes transport.** Is Hermes callable as an HTTP API from the container, or only as
   CLI/host process? Decides whether the first `AiBackend` is HTTP or a subprocess bridge.

Design questions still open:

- Item-kind schemas and the `mail.classify` bucket definitions — settle before the first
  processor.
- Push transport from a home server to iOS, and how the app reaches the server outside
  the home network.
- Prompt/response format per harness and how to validate structured output cheaply.
- Trend series as daily snapshots + raw items (leaning) vs. on-demand aggregation.
- Whether processors can be declared per connector or stay purely core.
