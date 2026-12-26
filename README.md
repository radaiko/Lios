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

> Status: early. Slice 1 (AI usage: server, connectors, SwiftUI screen) is in progress.

## Server

Workspace: `crates/connector-sdk` (connector trait), `crates/connectors` (OpenRouter,
Claude, Codex via LiteLLM), `crates/server` (append-only SQLite history, 15-minute
scheduler, bearer-token JSON API).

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
| `LIOS_SNAPSHOT_INTERVAL_SECS` | no | `900` | snapshot interval (15 minutes) |
| `LIOS_STALE_AFTER_SECS` | no | `1800` | age at which a source is reported stale |
| `LIOS_TZ` | no | `UTC` | IANA timezone for server-side day/month boundaries (e.g. `Europe/Vienna`) |
| `OPENROUTER_API_KEY` | for OpenRouter | — | normal OpenRouter API key |
| `OPENROUTER_MANAGEMENT_KEY` | no | — | OpenRouter management key, used only for `GET /api/v1/activity` (weekly/monthly request counts; without it the app shows "needs management key") |
| `LITELLM_BASE_URL` | for Codex | — | LiteLLM proxy base URL |
| `LITELLM_API_KEY` | for Codex | — | dedicated key allowed to read `GET /user/daily/activity` |

Endpoints (all except `/healthz` require `Authorization: Bearer <LIOS_APP_TOKEN>`):

- `GET /healthz`
- `GET /v1/ai-usage/latest`
- `GET /v1/ai-usage/history?provider=openrouter&limit=100`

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
Set the server base URL and bearer token in the app's Settings sheet; the screen lists
each source with its status (OK / stale / failed / not connected), when the values were
fetched, usd limits, balance and spend, and supports pull to refresh. For OpenRouter it
shows the account balance, account spend today and the number of requests for the last
7 completed UTC days and the current UTC month (today excluded; activity days are UTC).
Per-API-key values (key limit/remaining and key spend) are not shown.

## License

Proprietary, source-available. See [LICENSE](LICENSE): you may read this code, but you
may not use, copy, modify or distribute it without written permission from the owner.
