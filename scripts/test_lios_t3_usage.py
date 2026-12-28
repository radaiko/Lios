import contextlib
import importlib.util
import io
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import date, datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SCRIPT = pathlib.Path(__file__).with_name("lios-t3-usage.py")
SPEC = importlib.util.spec_from_file_location("lios_t3_usage", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def fixture_bucket(day, provider, model, totals, cost_usd, unpriced=0):
    return {
        "day": day,
        "provider": provider,
        "model": model,
        "sourcePath": "/home/example/.claude/projects",
        "totals": totals,
        "costUsd": cost_usd,
        "records": 3,
        "unpricedRecords": 0 if unpriced == 0 else 1,
        "unpricedTokens": unpriced,
        "sessions": 1,
        "extraField": "ignored",
    }


def totals(uncached=0, cached=0, cache_creation=0, output=0, reasoning=0):
    return {
        "uncachedInputTokens": uncached,
        "cachedInputTokens": cached,
        "cacheCreationTokens": cache_creation,
        "outputTokens": output,
        "reasoningTokens": reasoning,
    }


def ok_source(**overrides):
    source = {
        "status": "ok",
        "skippedFiles": 0,
        "malformedRecords": 0,
        "message": None,
        "path": "/home/example/.claude/projects",
    }
    source.update(overrides)
    return source


def document(
    buckets,
    contract=6,
    since="2030-01-01",
    until="2030-01-05",
    access_requests=None,
    sources=None,
):
    return {
        "contractVersion": contract,
        "readAt": "2030-01-05T10:00:00.000Z",
        "timeZone": "UTC",
        "sinceDay": since,
        "untilDay": until,
        "accessRequests": [] if access_requests is None else access_requests,
        "sources": [ok_source()] if sources is None else sources,
        "extraTopLevel": {"ignored": True},
        "buckets": buckets,
    }


def clean_env(**extra):
    env = {
        key: value
        for key, value in os.environ.items()
        if key
        not in {
            "LIOS_URL",
            "LIOS_T3_UPLOAD_TOKEN",
            "LIOS_T3_UPLOAD_TOKEN_FILE",
            "LIOS_T3_MACHINE",
        }
    }
    env.update(extra)
    return env


class PayloadTests(unittest.TestCase):
    def test_only_payload_fields_are_sent_and_extra_fields_ignored(self):
        data = document(
            [
                fixture_bucket(
                    "2030-01-02",
                    "claude",
                    "claude-x",
                    totals(uncached=6, cached=100, cache_creation=20, output=50, reasoning=10),
                    0.5,
                )
            ]
        )
        payload = MODULE.build_payload(data, "laptop", "2030-01-01", "2030-01-05")
        self.assertEqual(
            set(payload.keys()), {"machine", "since_day", "until_day", "buckets"}
        )
        self.assertEqual(payload["machine"], "laptop")
        self.assertEqual(payload["since_day"], "2030-01-01")
        self.assertEqual(payload["until_day"], "2030-01-05")
        bucket = payload["buckets"][0]
        self.assertEqual(
            set(bucket.keys()),
            {
                "day",
                "provider",
                "model",
                "uncached_input_tokens",
                "cached_input_tokens",
                "cache_creation_tokens",
                "output_tokens",
                "reasoning_tokens",
                "cost_usd",
                "unpriced_tokens",
            },
        )
        self.assertEqual(bucket["uncached_input_tokens"], 6)
        self.assertEqual(bucket["cached_input_tokens"], 100)
        self.assertEqual(bucket["cache_creation_tokens"], 20)
        self.assertEqual(bucket["output_tokens"], 50)
        # reasoningTokens is part of outputTokens and never added on top.
        self.assertEqual(bucket["reasoning_tokens"], 10)
        self.assertEqual(bucket["cost_usd"], 0.5)
        self.assertEqual(bucket["unpriced_tokens"], 0)
        text = json.dumps(payload)
        self.assertNotIn("sourcePath", text)
        self.assertNotIn("/home/", text)
        self.assertNotIn("records", text)

    def test_buckets_with_same_day_provider_model_are_summed(self):
        data = document(
            [
                fixture_bucket(
                    "2030-01-02",
                    "codex",
                    "gpt-x",
                    totals(uncached=10, cached=20, cache_creation=3, output=40, reasoning=7),
                    0.25,
                    unpriced=5,
                ),
                fixture_bucket(
                    "2030-01-02",
                    "codex",
                    "gpt-x",
                    totals(uncached=1, cached=2, cache_creation=4, output=8, reasoning=2),
                    0.5,
                    unpriced=1,
                ),
                fixture_bucket(
                    "2030-01-03",
                    "codex",
                    "gpt-x",
                    totals(uncached=1),
                    0.1,
                ),
                fixture_bucket(
                    "2030-01-02",
                    "claude",
                    "claude-x",
                    totals(output=5),
                    0.4,
                ),
            ]
        )
        payload = MODULE.build_payload(data, "laptop", "2030-01-01", "2030-01-05")
        buckets = payload["buckets"]
        self.assertEqual(len(buckets), 3)
        self.assertEqual(
            [(b["day"], b["provider"], b["model"]) for b in buckets],
            [
                ("2030-01-02", "claude", "claude-x"),
                ("2030-01-02", "codex", "gpt-x"),
                ("2030-01-03", "codex", "gpt-x"),
            ],
        )
        summed = buckets[1]
        self.assertEqual(summed["uncached_input_tokens"], 11)
        self.assertEqual(summed["cached_input_tokens"], 22)
        self.assertEqual(summed["cache_creation_tokens"], 7)
        self.assertEqual(summed["output_tokens"], 48)
        self.assertEqual(summed["reasoning_tokens"], 9)
        self.assertEqual(summed["unpriced_tokens"], 6)
        self.assertAlmostEqual(summed["cost_usd"], 0.75)

    def test_unknown_contract_version_is_an_error(self):
        data = document([], contract=5)
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(data, "laptop", "2030-01-01", "2030-01-05")
        data = document([], contract=True)
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(data, "laptop", "2030-01-01", "2030-01-05")

    def test_missing_or_invalid_fields_are_errors(self):
        base = fixture_bucket(
            "2030-01-02", "claude", "claude-x", totals(uncached=1), 0.1
        )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([dict(base, day="2030-02-30")]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([dict(base, provider="")]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        bad_totals = dict(base["totals"])
        bad_totals["outputTokens"] = -1
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([dict(base, totals=bad_totals)]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([dict(base, costUsd=-0.1)]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([]),
                "laptop",
                "2030-01-05",
                "2030-01-01",
            )

    def test_scan_partial_or_invalid_fields_are_refused(self):
        empty = document([])
        # Accepted scan states: ok and missing (even with omitted counters).
        MODULE.build_payload(
            document([], sources=[{"status": "missing"}]),
            "laptop",
            "2030-01-01",
            "2030-01-05",
        )
        # Unresolved access requests abort.
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([], access_requests=[{"path": "/home/example/.claude/x"}]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        # Skipped files abort.
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([], sources=[ok_source(skippedFiles=2)]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        # A source error status aborts.
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                document([], sources=[ok_source(status="error")]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        # Missing or invalid top-level fields are errors.
        missing_access = dict(empty)
        del missing_access["accessRequests"]
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                missing_access, "laptop", "2030-01-01", "2030-01-05"
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                dict(empty, accessRequests={}),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        missing_sources = dict(empty)
        del missing_sources["sources"]
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                missing_sources, "laptop", "2030-01-01", "2030-01-05"
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                dict(empty, sources={}),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                dict(empty, sources=[ok_source(skippedFiles="0")]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(
                dict(empty, sources=[ok_source(skippedFiles=-1)]),
                "laptop",
                "2030-01-01",
                "2030-01-05",
            )

    def test_malformed_records_only_warns(self):
        data = document([], sources=[ok_source(malformedRecords=3)])
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            payload = MODULE.build_payload(
                data, "laptop", "2030-01-01", "2030-01-05"
            )
        self.assertEqual(payload["buckets"], [])
        self.assertIn("warning", stderr.getvalue())
        self.assertIn("3 malformed", stderr.getvalue())

    def test_document_must_carry_valid_since_and_until_days(self):
        data = document([])
        for field in ("sinceDay", "untilDay"):
            missing = dict(data)
            del missing[field]
            with self.assertRaises(MODULE.CollectorError):
                MODULE.build_payload(
                    missing, "laptop", "2030-01-01", "2030-01-05"
                )
            invalid = dict(data)
            invalid[field] = "2030-1-1"
            with self.assertRaises(MODULE.CollectorError):
                MODULE.build_payload(
                    invalid, "laptop", "2030-01-01", "2030-01-05"
                )

    def test_range_limit_is_400_days_inclusive(self):
        # 400 days inclusive: 2029-01-01 .. 2030-02-04.
        data = document([], since="2029-01-01", until="2030-02-04")
        MODULE.build_payload(data, "laptop", "2029-01-01", "2030-02-04")
        data = document([], since="2029-01-01", until="2030-02-05")
        with self.assertRaises(MODULE.CollectorError):
            MODULE.build_payload(data, "laptop", "2029-01-01", "2030-02-05")


class CliTests(unittest.TestCase):
    def test_dry_run_with_input_needs_machine_but_no_url_or_token(self):
        today = datetime.now(timezone.utc).date().isoformat()
        data = document(
            [fixture_bucket(today, "claude", "claude-x", totals(uncached=1), 0.1)],
            since=today,
            until=today,
        )
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "usage.json")
            with open(path, "w", encoding="utf-8") as handle:
                json.dump(data, handle)
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--input", path, "--dry-run"],
                capture_output=True,
                text=True,
                env=clean_env(LIOS_T3_MACHINE="fixture-box"),
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            payload = json.loads(result.stdout)
            self.assertEqual(payload["machine"], "fixture-box")
            self.assertEqual(payload["since_day"], today)
            self.assertEqual(payload["until_day"], today)
            self.assertEqual(payload["buckets"][0]["uncached_input_tokens"], 1)

            missing_machine = subprocess.run(
                [sys.executable, str(SCRIPT), "--input", path, "--dry-run"],
                capture_output=True,
                text=True,
                env=clean_env(),
                check=False,
            )
            self.assertNotEqual(missing_machine.returncode, 0)
            self.assertIn("LIOS_T3_MACHINE", missing_machine.stderr)
            self.assertEqual(missing_machine.stdout, "")

    def test_upload_requires_machine_name_too(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "usage.json")
            with open(path, "w", encoding="utf-8") as handle:
                json.dump(document([]), handle)
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--input",
                    path,
                ],
                capture_output=True,
                text=True,
                env=clean_env(
                    LIOS_URL="http://127.0.0.1:1",
                    LIOS_T3_UPLOAD_TOKEN="test-token-0123456789",
                ),
                check=False,
            )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("LIOS_T3_MACHINE", result.stderr)

    def test_input_missing_since_or_until_is_an_error(self):
        with tempfile.TemporaryDirectory() as directory:
            for field in ("sinceDay", "untilDay"):
                data = document([])
                del data[field]
                path = os.path.join(directory, f"missing-{field}.json")
                with open(path, "w", encoding="utf-8") as handle:
                    json.dump(data, handle)
                result = subprocess.run(
                    [sys.executable, str(SCRIPT), "--input", path, "--dry-run"],
                    capture_output=True,
                    text=True,
                    env=clean_env(LIOS_T3_MACHINE="fixture-box"),
                    check=False,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")

    def test_days_outside_1_to_400_fail_before_reading_input(self):
        for days in ("0", "401"):
            result = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--days",
                    days,
                    "--input",
                    "/nonexistent/lios-t3.json",
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
                env=clean_env(LIOS_T3_MACHINE="fixture-box"),
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("--days", result.stderr)
            self.assertNotIn("nonexistent", result.stderr)

    def test_default_range_is_seven_days_and_t3_output_needs_its_days(self):
        with tempfile.TemporaryDirectory() as directory:
            bin_dir = os.path.join(directory, "bin")
            os.makedirs(bin_dir)
            args_file = os.path.join(directory, "args.txt")
            fake_t3 = os.path.join(bin_dir, "t3")
            with open(fake_t3, "w", encoding="utf-8") as handle:
                handle.write(
                    "#!/usr/bin/env python3\n"
                    "import json, sys\n"
                    f"open({args_file!r}, 'w').write(json.dumps(sys.argv[1:]))\n"
                    "args = sys.argv[1:]\n"
                    "since = args[args.index('--since') + 1]\n"
                    "until = args[args.index('--until') + 1]\n"
                    "print(json.dumps({\n"
                    "  'contractVersion': 6, 'sinceDay': since, 'untilDay': until,\n"
                    "  'accessRequests': [],\n"
                    "  'sources': [{'status': 'ok', 'skippedFiles': 0, 'malformedRecords': 0}],\n"
                    "  'buckets': []\n"
                    "}))\n"
                )
            os.chmod(fake_t3, 0o755)
            env = clean_env(LIOS_T3_MACHINE="fixture-box")
            env["PATH"] = bin_dir + os.pathsep + env.get("PATH", "")
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--dry-run"],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            payload = json.loads(result.stdout)
            since = date.fromisoformat(payload["since_day"])
            until = date.fromisoformat(payload["until_day"])
            self.assertEqual((until - since).days, 6)
            self.assertEqual(until, datetime.now(timezone.utc).date())
            with open(args_file, "r", encoding="utf-8") as handle:
                command_args = json.load(handle)
            self.assertEqual(
                command_args,
                [
                    "usage",
                    "tokens",
                    "--since",
                    payload["since_day"],
                    "--until",
                    payload["until_day"],
                ],
            )

            # t3 output without sinceDay/untilDay is refused, not defaulted.
            with open(fake_t3, "w", encoding="utf-8") as handle:
                handle.write(
                    "#!/usr/bin/env python3\n"
                    "import json\n"
                    "print(json.dumps({'contractVersion': 6, 'accessRequests': [],\n"
                    "  'sources': [{'status': 'ok', 'skippedFiles': 0, 'malformedRecords': 0}],\n"
                    "  'buckets': []}))\n"
                )
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--dry-run"],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertNotEqual(result.returncode, 0)


class UploadServerTests(unittest.TestCase):
    def start_server(self, responder):
        requests = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                requests.append(
                    {
                        "method": "POST",
                        "path": self.path,
                        "authorization": self.headers.get("Authorization"),
                        "content_type": self.headers.get("Content-Type"),
                        "body": body,
                    }
                )
                status, headers, response_body = responder(self.path)
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(response_body)))
                self.end_headers()
                self.wfile.write(response_body)

            def do_GET(self):
                requests.append(
                    {
                        "method": "GET",
                        "path": self.path,
                        "authorization": self.headers.get("Authorization"),
                    }
                )
                self.send_response(200)
                self.end_headers()

            def log_message(self, format, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}/v1/t3-usage", requests

    def sample_payload(self):
        return {
            "machine": "laptop",
            "since_day": "2030-01-01",
            "until_day": "2030-01-05",
            "buckets": [
                fixture_bucket("2030-01-02", "claude", "claude-x", totals(uncached=1), 0.1)
            ],
        }

    def test_success_requires_http_200_and_matching_accepted_count(self):
        url, requests = self.start_server(
            lambda path: (200, {}, b'{"accepted": 1}')
        )
        payload = self.sample_payload()
        MODULE.send_payload(payload, url, "secret-upload-token-0123456789")
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["method"], "POST")
        self.assertEqual(
            requests[0]["authorization"], "Bearer secret-upload-token-0123456789"
        )
        self.assertEqual(requests[0]["content_type"], "application/json")
        self.assertEqual(json.loads(requests[0]["body"]), payload)

    def test_non_200_or_wrong_accepted_count_fails(self):
        for status, body in (
            (201, b'{"accepted": 1}'),
            (200, b'{"accepted": 0}'),
            (200, b"[]"),
            (200, b"not json"),
            (200, b"{}"),
        ):
            url, _ = self.start_server(lambda path, s=status, b=body: (s, {}, b))
            with self.subTest(status=status, body=body):
                with self.assertRaises(MODULE.CollectorError) as caught:
                    MODULE.send_payload(
                        self.sample_payload(), url, "secret-upload-token-0123456789"
                    )
                self.assertNotIn("secret-upload-token", str(caught.exception))

    def test_redirect_is_refused_and_not_followed(self):
        url, requests = self.start_server(
            lambda path: (
                302,
                {"Location": "/somewhere-else"},
                b"",
            )
        )
        with self.assertRaises(MODULE.CollectorError):
            MODULE.send_payload(
                self.sample_payload(), url, "secret-upload-token-0123456789"
            )
        self.assertEqual(len(requests), 1)
        self.assertEqual(requests[0]["path"], "/v1/t3-usage")


if __name__ == "__main__":
    unittest.main()
