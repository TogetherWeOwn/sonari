from contextlib import nullcontext
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import load_test


class RateProbeTest(unittest.TestCase):
    def test_hot_and_control_keys_use_the_same_connection(self):
        connection = object()
        client = Mock()
        client.connect.return_value = nullcontext(connection)
        ok = load_test.Reply(200, {}, {"rid": "test-rid", "colo": "CDG"}, 1)
        throttled = load_test.Reply(429, {"error": {"code": "rate_limit_exceeded"}},
                                    {"rid": "test-rid", "retry": "60", "colo": "CDG"}, 1)
        client.request_on.side_effect = [ok] * 61 + [throttled, ok]

        with patch.object(load_test.time, "sleep"):
            report = load_test.rate_probe(client)

        self.assertEqual(report["hot_key"]["http"], {200: 61, 429: 1})
        self.assertEqual(report["hot_key"]["errors"], {"rate_limit_exceeded": 1})
        self.assertEqual(report["control_key"]["http"], {200: 1})
        self.assertEqual(report["by_colo"], {"CDG": 63})
        calls = [call.args[:2] for call in client.request_on.call_args_list]
        self.assertEqual(calls, [(connection, 0)] * 62 + [(connection, 1)])

    def test_probe_is_bounded_and_reports_no_throttling(self):
        client = Mock()
        client.connect.return_value = nullcontext(object())
        client.request_on.return_value = load_test.Reply(200, {}, {"rid": "test-rid", "colo": "CDG"}, 1)
        with patch.object(load_test.time, "sleep"):
            report = load_test.rate_probe(client)
        self.assertEqual(report["hot_key"]["http"], {200: 120})
        self.assertEqual(report["control_key"]["http"], {200: 1})


class QueueTelemetryTest(unittest.TestCase):
    def test_serial_transfers_pass_without_retries(self):
        result = {
            "queue": {"tracks": 60, "batches": 60, "messages": 60, "max_batch_size": 1,
                      "overlapping_transfers": 0, "pace_retries": 0},
            "cpu_ms": {"queue": {"samples": 60, "p50": 4, "p95": 6}},
            "cpu_limit_ms": 300_000,
            "fixture_logins": 1,
            "kv_write_errors": 0,
        }
        load_test.verify_telemetry(result, 60)
        result["queue"]["overlapping_transfers"] = 1
        with self.assertRaisesRegex(load_test.ContractError, "serial transfers"):
            load_test.verify_telemetry(result, 60)

    def fault_album(self, attempts):
        job = "0" * 8 + "-0000-4000-8000-" + "0" * 12
        track = {"status": "done", "attempts": attempts, "retry_count": attempts - 1,
                 "last_error_code": "job_ledger_unavailable"}
        client = Mock()
        client.request.side_effect = [
            load_test.Reply(202, {"id": job, "progress": {"tracks_total": 16}}, {"rid": "r"}, 1),
            load_test.Reply(200, {"status": "running"}, {"rid": "r"}, 1),
            load_test.Reply(200, {"status": "done", "tracks": [track] * 16,
                                  "created_at_ms": 1_000, "finished_at_ms": 61_000},
                            {"rid": "r"}, 1),
        ]
        with patch.object(load_test.time, "sleep"):
            return load_test.ledger_fault_album(client)

    def test_ledger_fault_album_finishes_on_its_first_pass(self):
        report = self.fault_album(1)
        self.assertEqual((report["tracks"], report["track_deliveries"], report["wall_ms"]),
                         (16, 32, 60_000))

    def test_ledger_fault_album_rejects_spent_retries(self):
        with self.assertRaisesRegex(load_test.ContractError, "first pass"):
            self.fault_album(2)
