#!/usr/bin/env python3
"""Collect T3 Code token usage on a developer machine and push it to Lios.

Runs `t3 usage tokens --since ... --until ...` (UTC days, inclusive), keeps only
the fields Lios needs, and posts them to POST /v1/t3-usage with the dedicated
upload token. Python standard library only.
"""

import argparse
import json
import math
import os
import socket
import subprocess
import sys
import urllib.error
import urllib.request
from datetime import date, datetime, timedelta, timezone

CONTRACT_VERSION = 6
DEFAULT_DAYS = 35
MAX_NAME_LEN = 200


class CollectorError(Exception):
    """A failure that should be printed briefly and exit non-zero."""


def parse_day(field, raw):
    if not isinstance(raw, str) or len(raw) != 10:
        raise CollectorError(f"{field} must be a valid YYYY-MM-DD date")
    try:
        day = date.fromisoformat(raw)
    except ValueError:
        raise CollectorError(f"{field} must be a valid YYYY-MM-DD date") from None
    if day.isoformat() != raw:
        raise CollectorError(f"{field} must be a valid YYYY-MM-DD date")
    return day


def check_contract(data):
    if not isinstance(data, dict):
        raise CollectorError("t3 usage output is not a JSON object")
    version = data.get("contractVersion")
    if isinstance(version, bool) or not isinstance(version, int) or version != CONTRACT_VERSION:
        raise CollectorError(
            f"unsupported t3 usage contractVersion {version!r} (expected {CONTRACT_VERSION})"
        )


def parse_usage_json(text, source):
    try:
        data = json.loads(text)
    except json.JSONDecodeError as e:
        raise CollectorError(f"invalid {source} JSON: {e.msg}") from None
    if not isinstance(data, dict):
        raise CollectorError(f"{source} JSON is not an object")
    return data


def clean_name(field, value):
    if not isinstance(value, str):
        raise CollectorError(f"bucket {field} must be a string")
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in value):
        raise CollectorError(f"bucket {field} must not contain control characters")
    trimmed = value.strip()
    if not trimmed:
        raise CollectorError(f"bucket {field} must not be empty")
    if len(trimmed) > MAX_NAME_LEN:
        raise CollectorError(f"bucket {field} is too long (max {MAX_NAME_LEN} characters)")
    return trimmed


def nonneg_int(value, field):
    if isinstance(value, bool) or not isinstance(value, int):
        raise CollectorError(f"{field} must be an integer")
    if value < 0:
        raise CollectorError(f"{field} must not be negative")
    return value


def nonneg_number(value, field):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise CollectorError(f"{field} must be a number")
    number = float(value)
    if not math.isfinite(number) or number < 0:
        raise CollectorError(f"{field} must be a finite number >= 0")
    return number


def build_payload(data, machine, since_day, until_day):
    """Validate one `t3 usage tokens` JSON document and build the upload payload."""
    check_contract(data)
    since = parse_day("since_day", since_day)
    until = parse_day("until_day", until_day)
    if since > until:
        raise CollectorError("since_day must not be after until_day")
    machine = clean_name("machine", machine)

    raw_buckets = data.get("buckets")
    if not isinstance(raw_buckets, list):
        raise CollectorError("t3 usage output has no buckets array")

    totals = {}
    for index, bucket in enumerate(raw_buckets):
        if not isinstance(bucket, dict):
            raise CollectorError(f"bucket {index} is not an object")
        day = parse_day(f"bucket {index} day", bucket.get("day")).isoformat()
        provider = clean_name("provider", bucket.get("provider"))
        model = clean_name("model", bucket.get("model"))
        bucket_totals = bucket.get("totals")
        if not isinstance(bucket_totals, dict):
            raise CollectorError(f"bucket {index} has no totals object")
        uncached = nonneg_int(
            bucket_totals.get("uncachedInputTokens"),
            f"bucket {index} uncachedInputTokens",
        )
        cached = nonneg_int(
            bucket_totals.get("cachedInputTokens"),
            f"bucket {index} cachedInputTokens",
        )
        cache_creation = nonneg_int(
            bucket_totals.get("cacheCreationTokens"),
            f"bucket {index} cacheCreationTokens",
        )
        output = nonneg_int(
            bucket_totals.get("outputTokens"),
            f"bucket {index} outputTokens",
        )
        reasoning = nonneg_int(
            bucket_totals.get("reasoningTokens"),
            f"bucket {index} reasoningTokens",
        )
        cost = nonneg_number(bucket.get("costUsd"), f"bucket {index} costUsd")
        unpriced = nonneg_int(
            bucket.get("unpricedTokens"),
            f"bucket {index} unpricedTokens",
        )

        key = (day, provider, model)
        entry = totals.get(key)
        if entry is None:
            entry = {
                "uncached_input_tokens": 0,
                "cached_input_tokens": 0,
                "cache_creation_tokens": 0,
                "output_tokens": 0,
                "reasoning_tokens": 0,
                "cost_usd": 0.0,
                "unpriced_tokens": 0,
            }
            totals[key] = entry
        entry["uncached_input_tokens"] += uncached
        entry["cached_input_tokens"] += cached
        entry["cache_creation_tokens"] += cache_creation
        entry["output_tokens"] += output
        entry["reasoning_tokens"] += reasoning
        entry["cost_usd"] += cost
        entry["unpriced_tokens"] += unpriced

    buckets = []
    for day, provider, model in sorted(totals):
        entry = totals[(day, provider, model)]
        buckets.append(
            {
                "day": day,
                "provider": provider,
                "model": model,
                "uncached_input_tokens": entry["uncached_input_tokens"],
                "cached_input_tokens": entry["cached_input_tokens"],
                "cache_creation_tokens": entry["cache_creation_tokens"],
                "output_tokens": entry["output_tokens"],
                "reasoning_tokens": entry["reasoning_tokens"],
                "cost_usd": round(entry["cost_usd"], 10),
                "unpriced_tokens": entry["unpriced_tokens"],
            }
        )
    return {
        "machine": machine,
        "since_day": since.isoformat(),
        "until_day": until.isoformat(),
        "buckets": buckets,
    }


def run_t3(since_day, until_day):
    command = [
        "t3",
        "usage",
        "tokens",
        "--since",
        since_day,
        "--until",
        until_day,
    ]
    try:
        completed = subprocess.run(
            command,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as e:
        raise CollectorError(f"could not run t3: {e.strerror or e}") from None
    if completed.returncode != 0:
        detail = ""
        lines = [line.strip() for line in completed.stderr.splitlines() if line.strip()]
        if lines:
            detail = f": {lines[-1][:200]}"
        raise CollectorError(
            f"t3 usage tokens failed (exit {completed.returncode}){detail}"
        )
    # Parse stdout only; stderr is never part of the JSON document.
    return completed.stdout


def read_token():
    token = os.environ.get("LIOS_T3_UPLOAD_TOKEN", "").strip()
    if token:
        return token
    path = os.environ.get("LIOS_T3_UPLOAD_TOKEN_FILE", "").strip()
    if path:
        try:
            with open(path, "r", encoding="utf-8") as handle:
                token = handle.read().strip()
        except OSError as e:
            raise CollectorError(
                f"cannot read LIOS_T3_UPLOAD_TOKEN_FILE: {e.strerror or e}"
            ) from None
        if not token:
            raise CollectorError("LIOS_T3_UPLOAD_TOKEN_FILE is empty")
        return token
    raise CollectorError(
        "LIOS_T3_UPLOAD_TOKEN or LIOS_T3_UPLOAD_TOKEN_FILE is required"
    )


def upload_url():
    url = os.environ.get("LIOS_URL", "").strip()
    if not url:
        raise CollectorError("LIOS_URL is required")
    if not (url.startswith("http://") or url.startswith("https://")):
        raise CollectorError("LIOS_URL must start with http:// or https://")
    return url.rstrip("/") + "/v1/t3-usage"


def machine_name():
    configured = os.environ.get("LIOS_T3_MACHINE", "").strip()
    if configured:
        return configured
    try:
        hostname = socket.gethostname().strip()
    except OSError:
        hostname = ""
    return hostname or "unknown"


def send_payload(payload, url, token):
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
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            response.read()
    except urllib.error.HTTPError as e:
        detail = ""
        try:
            raw = e.read().decode("utf-8", "replace").strip()
            if raw:
                try:
                    parsed = json.loads(raw)
                    if isinstance(parsed, dict) and isinstance(parsed.get("error"), str):
                        detail = f": {parsed['error'][:200]}"
                    else:
                        detail = f": {raw[:200]}"
                except json.JSONDecodeError:
                    detail = f": {raw[:200]}"
        except OSError:
            pass
        raise CollectorError(f"upload failed: HTTP {e.code}{detail}") from None
    except urllib.error.URLError as e:
        raise CollectorError(f"upload failed: {e.reason}") from None
    except OSError as e:
        raise CollectorError(f"upload failed: {e.strerror or e}") from None


def parse_args(argv):
    parser = argparse.ArgumentParser(
        description="Push T3 Code token usage to Lios."
    )
    parser.add_argument(
        "--days",
        type=int,
        default=DEFAULT_DAYS,
        help=f"number of UTC days ending today (default {DEFAULT_DAYS})",
    )
    parser.add_argument(
        "--input",
        dest="input_file",
        metavar="FILE",
        help="read saved `t3 usage tokens` JSON instead of running t3",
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
        if args.days < 1:
            raise CollectorError("--days must be at least 1")
        today = datetime.now(timezone.utc).date()
        default_since = (today - timedelta(days=args.days - 1)).isoformat()
        default_until = today.isoformat()

        if args.input_file:
            try:
                with open(args.input_file, "r", encoding="utf-8") as handle:
                    raw = handle.read()
            except OSError as e:
                raise CollectorError(
                    f"cannot read input file: {e.strerror or e}"
                ) from None
            data = parse_usage_json(raw, "input")
        else:
            stdout = run_t3(default_since, default_until)
            data = parse_usage_json(stdout, "t3 usage")

        check_contract(data)
        # A saved or returned document carries the range it actually covers; fall
        # back to the requested range when those fields are absent.
        since_day = data.get("sinceDay")
        until_day = data.get("untilDay")
        if not isinstance(since_day, str) or not since_day:
            since_day = default_since
        if not isinstance(until_day, str) or not until_day:
            until_day = default_until

        payload = build_payload(data, machine_name(), since_day, until_day)
        if args.dry_run:
            print(json.dumps(payload, indent=2, sort_keys=True))
            return 0
        url = upload_url()
        token = read_token()
        send_payload(payload, url, token)
        return 0
    except CollectorError as e:
        print(f"lios-t3-usage: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
