# Lios — Requirements (v1)

Status: draft, 2026-12-26. Where this differs from [design.md](design.md), this file wins.

## Purpose

Open the app for 30 seconds and know: car status, financial gain or loss, anything down,
weight trend, solar production, and new mail per category.

## Scope

- One user. Only the owner writes plugins (connectors) for now.
- iPhone app plus self-hosted server.
- Reachable over VPN only; nothing is exposed publicly.
- No push notifications. The app is opened when wanted.
- The only write to an outside system is marking mail as read.
- Data is at most 15 minutes old, with pull to refresh.

## Order of work

1. **AI usage**: the first slice, proving connector → server → app. It is in daily use
   before the next section starts.
2. Everything in the 30-second view.
3. Calendar, documents, news.

The order within steps 2 and 3 is not decided yet.

## Sections

| Section | Must show |
|---|---|
| AI usage (Claude, Codex, OpenRouter) | used and remaining per limit with reset time; money spent today and this month; prepaid balance |
| Car | battery and range; charging state; unlocked, windows or doors open; location |
| Solar | production |
| Finance | investment value change and net worth change, shown separately, today and this month |
| Health | weight from Apple Health; change today, over 7 and 30 days, and longer |
| Infrastructure | host or VM down; service unreachable; backup failed or overdue; storage or disk problem |
| Mail | new since last read, counted as important / action needed / FYI / newsletter; opening marks read |
| Calendar | today's and tomorrow's events |
| Documents | count of new documents, with those needing action highlighted |
| News | AI-prefiltered feed, driven by a stored custom prompt |

## Data sources

- Car and solar come from Home Assistant, read only. A direct car connector should also
  be possible later, so the car data must not be tied to Home Assistant.
- Finance is fetched automatically; manual file import is not wanted. Unofficial APIs or
  scraping are acceptable.
- Weight is read on the phone and uploaded by the app.

## AI

- The AI classifies mail. The owner can correct a category, and corrections are used in
  later classification.
- Mail, documents and finance data are processed by local models only.
- News may use cloud models. The prefilter prompt is editable and runs through an AI
  backend such as Hermes.

## Open

- Is automatic access possible for each bank and broker? Not checked.
- Which AI usage figures can each provider actually deliver? Not checked.
- May calendar data leave the home? Assumed local only until decided.
- News sources.
- How the app authenticates to the server inside the VPN.
