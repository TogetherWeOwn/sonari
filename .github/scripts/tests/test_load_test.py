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
        throttled = load_test.Reply(429, {"error": "rate_limit_exceeded"},
                                    {"rid": "test-rid", "retry": "60", "colo": "CDG"}, 1)
        client.request_on.side_effect = [ok] * 61 + [throttled, ok]

        with patch.object(load_test.time, "sleep"):
            report = load_test.rate_probe(client)

        self.assertEqual(report["hot_key"]["http"], {200: 61, 429: 1})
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
