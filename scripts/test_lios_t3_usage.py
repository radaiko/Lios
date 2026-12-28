import importlib.util
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timezone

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


def document(buckets, contract=6, since="2030-01-01", until="2030-01-05"):
    return {
        "contractVersion": contract,
        "readAt": "2030-01-05T10:00:00.000Z",
        "timeZone": "UTC",
        "sinceDay": since,
        "untilDay": until,
        "extraTopLevel": {"ignored": True},
        "buckets": buckets,
    }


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

    def test_dry_run_with_input_needs_no_url_or_token(self):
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
            env = {
                key: value
                for key, value in os.environ.items()
                if key
                not in {
                    "LIOS_URL",
                    "LIOS_T3_UPLOAD_TOKEN",
                    "LIOS_T3_UPLOAD_TOKEN_FILE",
                }
            }
            env["LIOS_T3_MACHINE"] = "fixture-box"
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--input", path, "--dry-run"],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
        self.assertEqual(result.returncode, 0, result.stderr)
        payload = json.loads(result.stdout)
        self.assertEqual(payload["machine"], "fixture-box")
        self.assertEqual(payload["since_day"], today)
        self.assertEqual(payload["until_day"], today)
        self.assertEqual(payload["buckets"][0]["uncached_input_tokens"], 1)


if __name__ == "__main__":
    unittest.main()
