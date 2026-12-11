import ast
from datetime import datetime, timedelta, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
import sys
import unittest
from unittest.mock import Mock


sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "ops" / "launch-alerts"))
import check


class LaunchAlertTest(unittest.TestCase):
    def setUp(self):
        self.now = datetime(2026, 12, 5, 6, tzinfo=timezone.utc)
        self.target = check.Target("catalog.example.com", "catalog", "jobs", "jobs-dead", "1" * 32)

    def test_inclusive_thresholds(self):
        metrics = {
            "http_5xx": 3, "http_5xx_rate": 0.05, "dead_letter_depth": 1,
            "oldest_queued_seconds": 600, "per_key_429": {"caller": 20}, "session_expired": 1,
        }
        self.assertEqual(check.evaluate(metrics), [
            "http_5xx_rate", "dead_letter_depth", "oldest_queued_seconds", "session_expired", "per_key_429",
        ])
        metrics.update(http_5xx=2, dead_letter_depth=0, oldest_queued_seconds=599,
                       per_key_429={"caller": 19, "other": 19}, session_expired=0)
        self.assertEqual(check.evaluate(metrics), [])

    def test_empty_telemetry_and_unavailable_metrics_have_distinct_status(self):
        collector = Mock(target=self.target, start=self.now - timedelta(minutes=15), end=self.now)
        collector.edge_http.return_value = (0, 0)
        collector.per_key_429.return_value = {}
        collector.request_log_count.return_value = 0
        collector.dead_letter_depth.return_value = 0
        collector.queue_age.return_value = 0
        collector.session_rejections.return_value = 0
        quiet = check.collect(collector, self.now, "1" * 40)
        self.assertTrue(quiet["ok"])
        self.assertIsNone(quiet["metrics"]["http_5xx_rate"])
        collector.edge_http.return_value = (20, 0)
        collector.dead_letter_depth.return_value = 1
        collector.queue_age.side_effect = check.Unavailable("invalid_oldest_timestamp")
        failed = check.collect(collector, self.now, "1" * 40)
        self.assertFalse(failed["ok"])
        self.assertIsNone(failed["metrics"]["per_key_429"])
        self.assertIsNone(failed["metrics"]["oldest_queued_seconds"])
        self.assertEqual(failed["breaches"], ["dead_letter_depth"])
        self.assertEqual(failed["errors"], {
            "oldest_queued_seconds": "invalid_oldest_timestamp",
            "per_key_429": "no_request_logs_with_edge_traffic",
        })

    def test_unavailable_reasons_are_fixed_codes(self):
        tree = ast.parse(Path(check.__file__).read_text())
        calls = [node for node in ast.walk(tree)
                 if isinstance(node, ast.Call) and getattr(node.func, "id", None) == "Unavailable"]
        self.assertTrue(calls)
        for call in calls:
            reason = call.args[0] if len(call.args) == 1 and not call.keywords else None
            with self.subTest(line=call.lineno):
                self.assertIsInstance(reason, ast.Constant, "a reason must be a literal code")
                self.assertRegex(str(reason.value), r"^[a-z][a-z0-9_]*$")

    def test_log_query_uses_numeric_429_and_label_only(self):
        response = {"result": {
            "run": {"status": "COMPLETED"},
            "calculations": [{"calculation": "count", "aggregates": [
                {"groups": [{"key": "key", "value": "caller"}], "value": 21},
            ]}],
        }}
        logs = Mock(return_value=response)
        collector = check.Collector("account", self.target, None, logs, self.now, self.now)
        self.assertEqual(collector.per_key_429(), {"caller": 21})
        _, body = logs.call_args.args
        self.assertEqual(body["parameters"]["filters"][1]["value"], 429)
        self.assertEqual(body["parameters"]["groupBys"], [{"type": "string", "value": "key"}])
        response["result"]["run"]["status"] = "FAILED"
        self.assertEqual(check.observe(collector.per_key_429), (None, "incomplete_log_aggregation"))

    def test_backlog_age_requires_a_valid_timestamp_when_messages_exist(self):
        collector = check.Collector("account", self.target, None, None, self.now, self.now)
        collector.queue_metrics = Mock(return_value={"backlog_count": 0, "oldest_message_timestamp_ms": 0})
        self.assertEqual(collector.queue_age(), 0)
        collector.queue_metrics.return_value["backlog_count"] = 1
        self.assertEqual(check.observe(collector.queue_age), (None, "invalid_oldest_timestamp"))
        ten_minutes_ago = datetime.now(timezone.utc) - timedelta(minutes=10)
        collector.queue_metrics.return_value["oldest_message_timestamp_ms"] = int(ten_minutes_ago.timestamp() * 1000)
        self.assertGreaterEqual(collector.queue_age(), 600)

    def test_backlog_age_is_the_older_of_the_copy_and_transfer_queues(self):
        target = check.Target("catalog.example.com", "catalog", "jobs", "jobs-dead", "1" * 32, ("jobs-copy",))
        collector = check.Collector("account", target, None, None, self.now, self.now)
        ten_minutes_ago = datetime.now(timezone.utc) - timedelta(minutes=10)
        waiting = {"backlog_count": 1, "oldest_message_timestamp_ms": int(ten_minutes_ago.timestamp() * 1000)}
        empty = {"backlog_count": 0, "oldest_message_timestamp_ms": 0}
        collector.queue_metrics = Mock(side_effect=lambda name: waiting if name == "jobs-copy" else empty)
        self.assertGreaterEqual(collector.queue_age(), 600)

    def test_backlog_age_includes_the_live_queue(self):
        target = check.Target("catalog.example.com", "catalog", "jobs", "jobs-dead", "1" * 32,
                              ("jobs-copy", "jobs-live"))
        collector = check.Collector("account", target, None, None, self.now, self.now)
        ten_minutes_ago = datetime.now(timezone.utc) - timedelta(minutes=10)
        waiting = {"backlog_count": 1, "oldest_message_timestamp_ms": int(ten_minutes_ago.timestamp() * 1000)}
        empty = {"backlog_count": 0, "oldest_message_timestamp_ms": 0}
        collector.queue_metrics = Mock(side_effect=lambda name: waiting if name == "jobs-live" else empty)
        self.assertGreaterEqual(collector.queue_age(), 600)

    def test_a_rejected_store_sign_in_is_counted_from_error_logs(self):
        response = {"result": {
            "run": {"status": "COMPLETED"},
            "calculations": [{"calculation": "count", "aggregates": [{"groups": [], "value": 2}]}],
        }}
        logs = Mock(return_value=response)
        collector = check.Collector("account", self.target, None, logs, self.now, self.now)
        self.assertEqual(collector.session_rejections(), 2)
        _, body = logs.call_args.args
        self.assertEqual(body["parameters"]["filters"][1]["value"], "session_expired")
        response["result"]["calculations"][0]["aggregates"] = []
        self.assertEqual(collector.session_rejections(), 0)

    def test_targets_follow_the_transfer_queue_and_add_the_copy_queue(self):
        import tomllib
        from pathlib import Path
        config = tomllib.loads(Path("workers/api/wrangler.toml").read_text())
        target = check.Target.from_config(config, "1" * 32, None)
        self.assertEqual((target.queue, target.front_queues),
                         ("catalog-api-jobs", ("catalog-api-jobs-copy", "catalog-api-jobs-live", "catalog-api-jobs-live-2")))
        self.assertEqual(target.dead_letter_queue, "catalog-api-jobs-dead")
        site = check.Target.from_config(
            {"env": {"test-site": {"name": "ts-sonari"}}}, None, "ts-sonari-pr1-api.example.workers.dev")
        self.assertEqual(site.front_queues, ("ts-sonari-pr1-jobs-copy", "ts-sonari-pr1-jobs-live",
                                             "ts-sonari-pr1-jobs-live-2"))

    def test_blocker_opens_on_breach_only_and_closes_on_confirmed_recovery(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "blockers.md"
            path.write_text("# Existing blockers\n")
            status = {"hostname": self.target.hostname, "environment": "production",
                      "ok": False, "breaches": []}
            check.update_blockers(path, status, self.now)
            self.assertEqual(path.read_text(), "# Existing blockers\n")
            status["breaches"] = ["dead_letter_depth"]
            check.update_blockers(path, status, self.now)
            check.update_blockers(path, status, self.now)
            self.assertEqual(path.read_text().count("BLOCKED:"), 1)
            path.write_text(path.read_text().rstrip() + " | RESOLVED (acknowledged)\n")
            check.update_blockers(path, status, self.now)
            self.assertEqual(path.read_text().count("BLOCKED:"), 1)
            status["breaches"] = []
            check.update_blockers(path, status, self.now)
            self.assertNotIn("RESOLVED:", path.read_text())
            status["ok"] = True
            check.update_blockers(path, status, self.now)
            check.update_blockers(path, status, self.now)
            self.assertEqual(path.read_text().count("RESOLVED:"), 1)
            status.update(ok=False, breaches=["dead_letter_depth"])
            check.update_blockers(path, status, self.now)
            self.assertEqual(path.read_text().count("BLOCKED:"), 2)


if __name__ == "__main__":
    unittest.main()
