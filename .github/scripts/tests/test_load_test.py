from collections import Counter
from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import load_test


class RateProbeTest(unittest.TestCase):
    def test_paced_batches_see_shared_limit_and_check_another_key(self):
        counts = Counter()

        def replies(calls, _request):
            # Admission uses the counts visible before the burst. The shared
            # counts are updated once the current batch finishes.
            responses = [
                load_test.Reply(429, {"error": "rate_limit_exceeded"},
                                {"rid": "test-rid", "retry": "60"}, 1)
                if counts[key] >= 60
                else load_test.Reply(200, {}, {"rid": "test-rid"}, 1)
                for key, _path in calls
            ]
            counts.update(key for key, _path in calls)
            return responses

        with patch.object(load_test, "simultaneous", side_effect=replies), \
             patch.object(load_test.time, "sleep") as sleep:
            report = load_test.rate_burst(Mock())
        self.assertEqual(report["hot_key"]["http"], {200: 72, 429: 24})
        self.assertEqual(report["control_key"]["http"], {200: 4})
        self.assertEqual(sleep.call_count, 3)

    def test_probe_is_bounded_and_reports_no_throttling(self):
        ok = load_test.Reply(200, {}, {"rid": "test-rid"}, 1)
        with patch.object(load_test, "simultaneous", side_effect=lambda calls, _: [ok] * len(calls)), \
             patch.object(load_test.time, "sleep"):
            report = load_test.rate_burst(Mock())
        self.assertEqual(report["batches"], 6)
        self.assertEqual(report["hot_key"]["http"], {200: 144})
