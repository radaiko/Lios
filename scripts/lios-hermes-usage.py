#!/usr/bin/env python3
"""Collect Hermes Agent token usage on a Hermes host and push it to Lios.

Reads `session_model_usage` from `~/.hermes/state.db` and every
`~/.hermes/profiles/<name>/state.db` (read-only), sums it per UTC day, provider,
model and cost status, and posts it to POST /v1/hermes-usage with the dedicated
upload token. Python standard library only.

A usage row counts on the UTC day of its `last_seen`: Hermes keeps one running
total per session, model and task, so a row cannot be split over days. The upload
covers the last 30 days, so that the day a row moved away from is replaced too.
"""

import argparse
import http.client
import json
import math
import os
import pathlib
import sqlite3
import stat
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta, timezone

# The app's longest period: a session that moves to a new day leaves no visible copy.
DEFAULT_DAYS = 30
MAX_DAYS = 400
MAX_NAME_LEN = 200
MAX_BUCKETS = 5000
BUSY_ATTEMPTS = 3
BUSY_TIMEOUT_SECS = 5
RETRY_PAUSE_SECS = 1
DEFAULT_PROFILE = "default"

TOKEN_FIELDS = (
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "reasoning_tokens",
)
COST_FIELDS = ("estimated_cost_usd", "actual_cost_usd")
COLUMNS = (
    ("model", "billing_provider", "cost_status", "cost_source", "first_seen", "last_seen")
    + TOKEN_FIELDS
    + COST_FIELDS
)
QUERY = f"SELECT {', '.join(COLUMNS)} FROM session_model_usage"


class CollectorError(Exception):
    """A failure that should be printed briefly and exit non-zero."""


class BadRow(Exception):
    """One usage row that cannot be counted."""


def warn(message):
    print(f"lios-hermes-usage: warning: {message}", file=sys.stderr)


def access_error(path, reason):
    # A partial upload would erase the days of what was left out.
    return CollectorError(f"cannot access {path}: {reason}")


def look_up(path):
    """stat() of `path`, or None only when nothing is there, not even a broken link."""
    try:
        os.lstat(path)
    except (FileNotFoundError, NotADirectoryError):
        return None
    except OSError as e:
        raise access_error(path, e.strerror) from None
    try:
        return os.stat(path)
    except OSError as e:
        raise access_error(path, e.strerror) from None


def is_database(path):
    found = look_up(path)
    if found is None:
        return False
    if not stat.S_ISREG(found.st_mode):
        raise access_error(path, "not a file")
    return True


def profile_names(home):
    profiles = home / "profiles"
    if look_up(profiles) is None:
        return []
    try:
        with os.scandir(profiles) as entries:
            names = sorted(entry.name for entry in entries)
    except OSError as e:
        raise CollectorError(f"cannot list Hermes profiles: {e.strerror}") from None
    for name in names:
        # A broken link to a profile would otherwise look like one without a database.
        look_up(profiles / name)
    return names


def discover(home, wanted):
    """Return (profile, state.db path) pairs; `wanted` limits them to those names."""
    candidates = [(DEFAULT_PROFILE, home / "state.db")]
    candidates += [(name, home / "profiles" / name / "state.db") for name in profile_names(home)]
    found = {
        name: path
        for name, path in candidates
        if (not wanted or name in wanted) and is_database(path)
    }
    missing = sorted(set(wanted) - set(found))
    if missing:
        raise CollectorError(f"no state.db for HERMES_PROFILE {', '.join(missing)}")
    if not found:
        # An empty upload would erase this machine's days on the server.
        raise CollectorError(f"no Hermes state.db found under {home}")
    return list(found.items())


def read_rows(profile, path):
    """All usage rows of one database, or None when it has no usage table yet."""
    uri = path.resolve().as_uri() + "?mode=ro"
    for attempt in range(1, BUSY_ATTEMPTS + 1):
        connection = None
        try:
            connection = sqlite3.connect(uri, uri=True, timeout=BUSY_TIMEOUT_SECS)
            connection.text_factory = lambda raw: raw.decode("utf-8", "replace")
            table = connection.execute(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_model_usage'"
            ).fetchone()
            if table is None:
                return None
            return [dict(zip(COLUMNS, row)) for row in connection.execute(QUERY)]
        except sqlite3.Error as e:
            text = str(e)
            busy = "locked" in text or "busy" in text
            if not busy or attempt == BUSY_ATTEMPTS:
                # A partial upload would erase the unread profile's days.
                raise CollectorError(f"cannot read profile {profile}: {text}") from None
            time.sleep(RETRY_PAUSE_SECS)
        finally:
            if connection is not None:
                connection.close()


def is_number(value):
    return (
        isinstance(value, (int, float))
        and not isinstance(value, bool)
        and math.isfinite(value)
    )


def label(value, fallback=""):
    """A provider, model or cost label as the server accepts it."""
    if value is None:
        return fallback
    if not isinstance(value, str) or any(ord(ch) < 32 or 127 <= ord(ch) < 160 for ch in value):
        raise BadRow
    trimmed = value.strip()
    if len(trimmed.encode("utf-8")) > MAX_NAME_LEN:
        raise BadRow
    return trimmed or fallback


def parse_row(row):
    seen = row["last_seen"] if row["last_seen"] is not None else row["first_seen"]
    if not is_number(seen):
        raise BadRow
    try:
        day = datetime.fromtimestamp(seen, timezone.utc).date()
    except (OverflowError, OSError, ValueError):
        raise BadRow from None
    key = (
        label(row["billing_provider"], "unknown"),
        label(row["model"], "unknown"),
        label(row["cost_status"]),
        label(row["cost_source"]),
    )
    values = {}
    for field in TOKEN_FIELDS:
        value = 0 if row[field] is None else row[field]
        if not isinstance(value, int) or value < 0:
            raise BadRow
        values[field] = value
    for field in COST_FIELDS:
        value = 0.0 if row[field] is None else row[field]
        if not is_number(value) or value < 0:
            raise BadRow
        values[field] = float(value)
    # The billed cost replaces the estimate of the same usage.
    if values["actual_cost_usd"] > 0:
        values["estimated_cost_usd"] = 0.0
    return day, key, values


def build_payload(databases, machine, since, until):
    """Sum the rows of all profiles that fall into since..=until."""
    machine = label(machine)
    totals = {}
    bad = 0
    readable = 0
    for profile, path in databases:
        rows = read_rows(profile, path)
        if rows is None:
            warn(f"profile {profile} has no session_model_usage table")
            continue
        readable += 1
        for row in rows:
            try:
                day, key, values = parse_row(row)
            except BadRow:
                bad += 1
                continue
            if not since <= day <= until:
                continue
            entry = totals.setdefault(
                (day.isoformat(),) + key, dict.fromkeys(TOKEN_FIELDS + COST_FIELDS, 0)
            )
            for field, value in values.items():
                entry[field] += value
    if not readable:
        raise CollectorError("no state.db has a session_model_usage table")
    if bad:
        warn(f"skipped {bad} unreadable usage row(s)")
    if len(totals) > MAX_BUCKETS:
        raise CollectorError(f"more than {MAX_BUCKETS} buckets; use a smaller --days")

    buckets = []
    for (day, provider, model, status, source), entry in sorted(totals.items()):
        bucket = {
            "day": day,
            "provider": provider,
            "model": model,
            "cost_status": status,
            "cost_source": source,
        }
        bucket.update(entry)
        for field in COST_FIELDS:
            bucket[field] = round(float(bucket[field]), 10)
        buckets.append(bucket)
    return {
        "machine": machine,
        "since_day": since.isoformat(),
        "until_day": until.isoformat(),
        "buckets": buckets,
    }


def read_token():
    token = configured_token()
    # Anything else makes urllib fail with the whole header in its message.
    if not all("!" <= ch <= "~" for ch in token):
        raise CollectorError("the upload token must be one line of printable ASCII")
    return token


def configured_token():
    token = os.environ.get("LIOS_HERMES_UPLOAD_TOKEN", "").strip()
    if token:
        return token
    path = os.environ.get("LIOS_HERMES_UPLOAD_TOKEN_FILE", "").strip()
    if path:
        try:
            with open(path, "r", encoding="utf-8") as handle:
                token = handle.read().strip()
        except OSError as e:
            raise CollectorError(
                f"cannot read LIOS_HERMES_UPLOAD_TOKEN_FILE: {e.strerror or e}"
            ) from None
        if not token:
            raise CollectorError("LIOS_HERMES_UPLOAD_TOKEN_FILE is empty")
        return token
    raise CollectorError(
        "LIOS_HERMES_UPLOAD_TOKEN or LIOS_HERMES_UPLOAD_TOKEN_FILE is required"
    )


def upload_url():
    url = os.environ.get("LIOS_URL", "").strip()
    if not url:
        raise CollectorError("LIOS_URL is required")
    if not (url.startswith("http://") or url.startswith("https://")):
        raise CollectorError("LIOS_URL must start with http:// or https://")
    return url.rstrip("/") + "/v1/hermes-usage"


def machine_name():
    configured = os.environ.get("LIOS_HERMES_MACHINE", "").strip()
    if not configured:
        raise CollectorError("LIOS_HERMES_MACHINE is required")
    return configured


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuse redirects so the bearer token is never forwarded to another URL."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def send_payload(payload, url, token):
    expected = len(payload.get("buckets", []))
    data = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    request = urllib.request.Request(
        url,
        data=data,
        method="POST",
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        },
    )
    opener = urllib.request.build_opener(_NoRedirectHandler())
    try:
        with opener.open(request, timeout=30) as response:
            status = response.status
            raw = response.read()
    except urllib.error.HTTPError as e:
        e.close()
        raise CollectorError(f"upload failed: HTTP {e.code}") from None
    except urllib.error.URLError as e:
        reason = getattr(e.reason, "strerror", None) or type(e.reason).__name__
        raise CollectorError(f"upload failed: {reason}") from None
    except OSError as e:
        raise CollectorError(f"upload failed: {e.strerror or type(e).__name__}") from None
    except (http.client.HTTPException, ValueError) as e:
        raise CollectorError(f"upload failed: {type(e).__name__}") from None
    if status != 200:
        raise CollectorError(f"upload failed: HTTP {status}")
    try:
        body = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        raise CollectorError("upload failed: invalid JSON response from server") from None
    if not isinstance(body, dict):
        raise CollectorError("upload failed: invalid JSON response from server")
    accepted = body.get("accepted")
    if (
        isinstance(accepted, bool)
        or not isinstance(accepted, int)
        or accepted != expected
    ):
        raise CollectorError(
            f"upload failed: the server did not accept all {expected} bucket(s)"
        )


def parse_args(argv):
    parser = argparse.ArgumentParser(description="Push Hermes Agent token usage to Lios.")
    parser.add_argument(
        "--days",
        type=int,
        default=DEFAULT_DAYS,
        help=f"number of UTC days ending today, 1..{MAX_DAYS} (default {DEFAULT_DAYS})",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the payload instead of sending it",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    try:
        if args.days < 1 or args.days > MAX_DAYS:
            raise CollectorError(f"--days must be between 1 and {MAX_DAYS}")
        machine = machine_name()
        today = datetime.now(timezone.utc).date()
        since = today - timedelta(days=args.days - 1)
        wanted = [
            name.strip()
            for name in os.environ.get("HERMES_PROFILE", "").split(",")
            if name.strip()
        ]
        databases = discover(pathlib.Path.home() / ".hermes", wanted)
        try:
            payload = build_payload(databases, machine, since, today)
        except BadRow:
            raise CollectorError("LIOS_HERMES_MACHINE is not a usable name") from None
        if args.dry_run:
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0
        url = upload_url()
        token = read_token()
        send_payload(payload, url, token)
        return 0
    except CollectorError as e:
        print(f"lios-hermes-usage: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
