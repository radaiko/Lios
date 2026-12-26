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

## What the AI providers report

Checked 2026-12-26.

| Provider | Reports | Does not report | Access |
|---|---|---|---|
| Claude (subscription) | used % and reset time for the session and week windows; extra-usage spend if enabled | money spent or balance for the subscription itself | OAuth login; undocumented endpoint, may change |
| Codex (subscription) | used % and reset time for the 5-hour and weekly windows, plan (live call not yet tested) | money spent | own OAuth device-code login (tokens stored by Lios; never another tool's auth file) |
| OpenRouter | account credits bought and used (so the balance); per key: limit, remaining, spend today; per day request counts (last 30 completed UTC days) with a management key | account-wide spend per day with a normal key | API key; management key for request counts |

So "money spent" applies to OpenRouter only. Account-wide spend per day and month is derived from
daily snapshots of the total used.

## History and recap

- The server stores the data locally, on the owner's own hardware, so it can show a recap per month
  and per year.
- History is collected from the first release of each connector, not added when the recap is built:
  values that were never stored usually cannot be fetched later.
- Daily values (balances, weight, solar production, usage and spend, counts) are kept permanently.
  *Assumption.*
- A recap stores counts for mail and documents, not copies of their content. *Assumption.*
- The history is backed up and restorable. *Assumption.*

The recap shows, per month and per year:

| Area | Shows | Stored for it |
|---|---|---|
| Money | net worth, investment gain or loss, AI spend | daily balances, investment values, spend |
| Health and energy | weight trend, solar production | weight measurements, daily production |
| Car | distance driven, charging | daily odometer reading, charging sessions or energy |
| Activity | mails, documents and events counted | daily counts per category |

Odometer and charging are needed for the recap even though the daily view does not show them.

## Phone-only data

- Data that exists only on the phone, such as Apple Health, is sent by the app to the server.
- The app keeps track of what was uploaded and catches up after being offline or off the VPN,
  without duplicates. It can also upload past history once.
- Uploads cannot be relied on to happen in the background, so opening the app always catches up.

## Data sources

- Car and solar come from Home Assistant, read only. A direct car connector should also
  be possible later, so the car data must not be tied to Home Assistant.
- Finance is fetched automatically; manual file import is not wanted. Unofficial APIs or
  scraping are acceptable.
- Weight is read on the phone (see above).

## AI

- The AI classifies mail. The owner can correct a category, and corrections are used in
  later classification.
- Mail, documents and finance data are processed by local models only.
- News may use cloud models. The prefilter prompt is editable and runs through an AI
  backend such as Hermes.

## Open

- Is automatic access possible for each bank and broker? Not checked.
- May calendar data leave the home? Assumed local only until decided.
- News sources.
- How the app authenticates to the server inside the VPN.
