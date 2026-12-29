import contextlib
import importlib.util
import io
import json
import os
import pathlib
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from datetime import datetime, time, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from unittest import mock

SCRIPT = pathlib.Path(__file__).with_name("lios-hermes-usage.py")
SPEC = importlib.util.spec_from_file_location("lios_hermes_usage", SCRIPT)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

TOKEN = "test-hermes-token-0123456789"
TODAY = datetime.now(timezone.utc).date()

SCHEMA = """CREATE TABLE session_model_usage (
    session_id TEXT, model TEXT, billing_provider TEXT, task TEXT,
    input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
    cache_write_tokens INTEGER, reasoning_tokens INTEGER,
    estimated_cost_usd REAL, actual_cost_usd REAL, cost_status TEXT, cost_source TEXT,
    first_seen REAL, last_seen REAL)"""


def at(days_ago, clock=time(12, 0)):
    return datetime.combine(TODAY - timedelta(days=days_ago), clock, timezone.utc).timestamp()


def row(**overrides):
    values = {
        "session_id": "s",
        "model": "deepseek-cheap",
        "billing_provider": "custom",
        "task": "",
        "input_tokens": 10,
        "output_tokens": 5,
        "cache_read_tokens": 3,
        "cache_write_tokens": 2,
        "reasoning_tokens": 1,
        "estimated_cost_usd": 0.0,
        "actual_cost_usd": 0.0,
        "cost_status": "unknown",
        "cost_source": "none",
        "first_seen": at(0),
        "last_seen": at(0),
    }
    values.update(overrides)
    return values


def make_db(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        db.execute("PRAGMA journal_mode=WAL")
        db.execute(SCHEMA)
        for values in rows:
            db.execute(
                f"INSERT INTO session_model_usage ({', '.join(values)}) "
                f"VALUES ({', '.join('?' * len(values))})",
                list(values.values()),
            )


class Base(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.home = pathlib.Path(directory.name)
        self.hermes = self.home / ".hermes"

    def run_script(self, *args, **env):
        base = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("LIOS_", "HERMES_"))
        }
        base.update(HOME=str(self.home), LIOS_HERMES_MACHINE="vm")
        base.update(env)
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            capture_output=True,
            text=True,
            env=base,
            check=False,
        )

    def payload(self, *args, **env):
        done = self.run_script("--dry-run", *args, **env)
        self.assertEqual(done.returncode, 0, done.stderr)
        return json.loads(done.stdout)


class CollectTests(Base):
    def test_all_profiles_are_summed_into_one_machine(self):
        make_db(self.hermes / "state.db", [row(), row(task="compression")])
        make_db(self.hermes / "profiles" / "dev" / "state.db", [row()])
        payload = self.payload()
        self.assertEqual(payload["machine"], "vm")
        self.assertEqual(len(payload["buckets"]), 1)
        bucket = payload["buckets"][0]
        self.assertEqual(bucket["input_tokens"], 30)
        self.assertEqual(bucket["cache_read_tokens"], 9)
        self.assertEqual(
            set(bucket),
            {"day", "provider", "model", "cost_status", "cost_source"}
            | set(MODULE.TOKEN_FIELDS)
            | set(MODULE.COST_FIELDS),
        )

    def test_profile_filter(self):
        make_db(self.hermes / "state.db", [row()])
        make_db(self.hermes / "profiles" / "dev" / "state.db", [row(model="auto-cloud")])
        payload = self.payload(HERMES_PROFILE="dev")
        self.assertEqual([b["model"] for b in payload["buckets"]], ["auto-cloud"])
        done = self.run_script("--dry-run", HERMES_PROFILE="nope")
        self.assertEqual(done.returncode, 1)
        self.assertIn("nope", done.stderr)

    def test_window_is_the_utc_day_of_last_seen(self):
        make_db(
            self.hermes / "state.db",
            [
                row(model="first-second", last_seen=at(29, time(0, 0, 0))),
                row(model="before", last_seen=at(30, time(23, 59, 59))),
                row(model="long-session", first_seen=at(60), last_seen=at(0)),
                row(model="no-last-seen", first_seen=at(1), last_seen=None),
            ],
        )
        payload = self.payload()
        self.assertEqual(payload["since_day"], (TODAY - timedelta(days=29)).isoformat())
        self.assertEqual(payload["until_day"], TODAY.isoformat())
        self.assertEqual(
            {b["model"]: b["day"] for b in payload["buckets"]},
            {
                "first-second": (TODAY - timedelta(days=29)).isoformat(),
                "long-session": TODAY.isoformat(),
                "no-last-seen": (TODAY - timedelta(days=1)).isoformat(),
            },
        )
        self.assertEqual(len(self.payload("--days", "31")["buckets"]), 4)
        self.assertEqual(len(self.payload("--days", "1")["buckets"]), 1)

    def test_the_billed_cost_is_chosen_row_by_row(self):
        labels = {"cost_status": "actual", "cost_source": "provider_cost_api"}
        make_db(
            self.hermes / "state.db",
            [
                row(estimated_cost_usd=9.0, actual_cost_usd=0.5, **labels),
                row(estimated_cost_usd=1.0, **labels),
            ],
        )
        bucket = self.payload()["buckets"][0]
        self.assertEqual((bucket["actual_cost_usd"], bucket["estimated_cost_usd"]), (0.5, 1.0))

    @unittest.skipIf(os.geteuid() == 0, "root reads everything")
    def test_an_inaccessible_profile_uploads_nothing(self):
        make_db(self.hermes / "state.db", [row()])
        profile = self.hermes / "profiles" / "dev"
        make_db(profile / "state.db", [row()])
        for locked in (profile, profile.parent):
            locked.chmod(0)
            try:
                done = self.run_script("--dry-run")
            finally:
                locked.chmod(0o700)
            self.assertEqual(done.returncode, 1, done.stdout)
            self.assertIn("cannot", done.stderr)

    def test_a_broken_database_entry_uploads_nothing(self):
        make_db(self.hermes / "state.db", [row()])
        profiles = self.hermes / "profiles"
        profiles.mkdir()
        gone = self.home / "gone"
        # A file between the profiles is no profile.
        (profiles / ".DS_Store").write_text("")
        self.assertEqual(len(self.payload()["buckets"]), 1)

        for broken, create in (
            (profiles / "dev" / "state.db", lambda p: p.symlink_to(gone)),
            (profiles / "dev" / "state.db", lambda p: p.mkdir()),
            (profiles / "dev", lambda p: p.symlink_to(gone)),
        ):
            broken.parent.mkdir(exist_ok=True)
            if broken.is_dir():
                broken.rmdir()
            create(broken)
            done = self.run_script("--dry-run")
            self.assertEqual(done.returncode, 1, done.stdout)
            self.assertIn("cannot access", done.stderr)
            if broken.is_symlink():
                broken.unlink()
            else:
                broken.rmdir()

        (profiles / ".DS_Store").unlink()
        profiles.rmdir()
        profiles.symlink_to(gone)
        self.assertEqual(self.run_script("--dry-run").returncode, 1)

    def test_cost_variants_stay_apart(self):
        make_db(
            self.hermes / "state.db",
            [
                row(),
                row(cost_status="estimated", cost_source="user_override", estimated_cost_usd=0.5),
                row(cost_status=None, cost_source=None, billing_provider=""),
            ],
        )
        buckets = self.payload()["buckets"]
        self.assertEqual(
            sorted((b["provider"], b["cost_status"], b["estimated_cost_usd"]) for b in buckets),
            [("custom", "estimated", 0.5), ("custom", "unknown", 0.0), ("unknown", "", 0.0)],
        )

    def test_bad_rows_are_skipped_with_a_count(self):
        make_db(
            self.hermes / "state.db",
            [
                row(),
                row(input_tokens=-1),
                row(output_tokens="many"),
                row(estimated_cost_usd=-2.0),
                row(model="a\nb"),
                row(first_seen=None, last_seen=None),
                row(last_seen=1e30),
            ],
        )
        done = self.run_script("--dry-run")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(done.stdout)["buckets"][0]["input_tokens"], 10)
        self.assertIn("skipped 6", done.stderr)

    def test_nothing_readable_uploads_nothing(self):
        done = self.run_script("--dry-run")
        self.assertEqual(done.returncode, 1)
        self.assertIn("no Hermes state.db", done.stderr)
        make_db(self.hermes / "state.db", [row()])
        broken = self.hermes / "profiles" / "dev" / "state.db"
        broken.parent.mkdir(parents=True)
        broken.write_bytes(b"not a database" * 100)
        done = self.run_script("--dry-run")
        self.assertEqual(done.returncode, 1)
        self.assertIn("cannot read profile dev", done.stderr)
        self.assertEqual(done.stdout, "")

    def test_database_is_opened_read_only_and_locks_are_retried(self):
        path = self.hermes / "state.db"
        make_db(path, [row()])
        real = sqlite3.connect
        calls = []

        def flaky(database, **options):
            calls.append(database)
            if len(calls) == 1:
                raise sqlite3.OperationalError("database is locked")
            connection = real(database, **options)
            with self.assertRaisesRegex(sqlite3.OperationalError, "readonly"):
                connection.execute("DELETE FROM session_model_usage")
            return connection

        with mock.patch.object(MODULE.sqlite3, "connect", flaky), mock.patch.object(
            MODULE.time, "sleep"
        ):
            self.assertEqual(len(MODULE.read_rows("default", path)), 1)
        self.assertEqual(len(calls), 2)
        self.assertTrue(calls[0].endswith("?mode=ro"))


class UploadTests(Base):
    def serve_raw(self, reply):
        """A server that answers with exactly these bytes."""

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                self.wfile.write(reply)
                self.close_connection = True

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}"

    def serve(self, status, accept=True):
        received = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                received.append((self.path, self.headers["Authorization"], body))
                reply = json.dumps(
                    {"accepted": len(body["buckets"]) if accept else 0, "error": "nope"}
                ).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return f"http://127.0.0.1:{server.server_port}", received

    def test_upload_sends_the_token_and_never_prints_it(self):
        make_db(self.hermes / "state.db", [row()])
        url, received = self.serve(200)
        token_file = self.home / "token"
        token_file.write_text(TOKEN + "\n")
        done = self.run_script(LIOS_URL=url, LIOS_HERMES_UPLOAD_TOKEN_FILE=str(token_file))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(received[0][0], "/v1/hermes-usage")
        self.assertEqual(received[0][1], f"Bearer {TOKEN}")
        self.assertNotIn(TOKEN, done.stdout + done.stderr)
        dry = self.run_script("--dry-run", LIOS_HERMES_UPLOAD_TOKEN=TOKEN)
        self.assertNotIn(TOKEN, dry.stdout + dry.stderr)

    def test_failed_uploads_exit_non_zero(self):
        make_db(self.hermes / "state.db", [row()])
        for status, accept in ((401, True), (302, True), (200, False)):
            url, _ = self.serve(status, accept)
            done = self.run_script(LIOS_URL=url, LIOS_HERMES_UPLOAD_TOKEN=TOKEN)
            self.assertEqual(done.returncode, 1, status)
            self.assertNotIn(TOKEN, done.stdout + done.stderr)

    def test_nothing_the_server_sends_is_printed(self):
        make_db(self.hermes / "state.db", [row()])
        header = f"Bearer {TOKEN}"
        encoded = "".join(f"%{ord(ch):02x}" for ch in header)
        escaped = "".join(f"\\u{ord(ch):04x}" for ch in header)
        replies = [
            f'HTTP/1.1 401 No\r\n\r\n{{"error": "{header}"}}',
            f"HTTP/1.1 401 No\r\n\r\n{encoded}",
            f'HTTP/1.1 500 No\r\n\r\n{{"error": "{escaped}"}}',
            f'HTTP/1.1 200 OK\r\n\r\n{{"accepted": "{header}"}}',
            f"{header}\r\n\r\n",
            f"HTTP/1.1 {header}\r\n\r\n",
        ]
        for reply in replies:
            url = self.serve_raw(reply.encode())
            done = self.run_script(LIOS_URL=url, LIOS_HERMES_UPLOAD_TOKEN=TOKEN)
            self.assertEqual(done.returncode, 1, reply)
            for secret in (TOKEN, encoded[21:], escaped[42:], "Traceback"):
                self.assertNotIn(secret, done.stdout + done.stderr, reply)

    def test_a_token_over_two_lines_is_refused_unprinted(self):
        make_db(self.hermes / "state.db", [row()])
        two_lines = self.home / "token"
        two_lines.write_text(f"{TOKEN}\n{TOKEN}\n")
        done = self.run_script(
            LIOS_URL="http://127.0.0.1:9", LIOS_HERMES_UPLOAD_TOKEN_FILE=str(two_lines)
        )
        self.assertEqual(done.returncode, 1)
        self.assertNotIn(TOKEN, done.stderr)

    def test_machine_name_is_required(self):
        make_db(self.hermes / "state.db", [row()])
        done = self.run_script("--dry-run", LIOS_HERMES_MACHINE="")
        self.assertEqual(done.returncode, 1)
        self.assertIn("LIOS_HERMES_MACHINE is required", done.stderr)


if __name__ == "__main__":
    unittest.main()
