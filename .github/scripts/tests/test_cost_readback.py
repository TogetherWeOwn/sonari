import datetime as dt
import runpy
import unittest
from pathlib import Path

READBACK = runpy.run_path(
    str(Path(__file__).resolve().parents[3] / "scripts/cost-readback.py")
)


def point(route, kind, report, *values):
    return {
        "blob1": "2026-12-03",
        "blob2": route,
        "blob3": kind,
        "blob4": report,
        **{f"double{i}": value for i, value in enumerate(values, 1)},
    }


class CostReadbackTest(unittest.TestCase):
    def test_selects_one_report_and_preserves_missing_data(self):
        rows = [
            point("summary", "summary", "second", 1, -1, -1, 3, 5, 720),
            {
                **point("/v1/search", "route", "second", 2, 1, 2, 1, 0, 0, 0, 0.5, 0, -1, -1, 3),
                "blob5": "v2",
            },
            point("summary", "summary", "first", 1, 3, 22, 3, 5, 720),
            point("/health", "route", "first", 1, 0, 0, 0, 0, 0, 0, -1, 0, -1, -1),
        ]
        missing, report = READBACK["reports"](rows, dt.date(2026, 12, 2), dt.date(2026, 12, 4))
        self.assertEqual(missing, {"day": "2026-12-02", "status": "missing"})
        self.assertIsNone(report["r2"]["stored_bytes"])
        self.assertEqual(report["r2"]["class_b_ops"], 5)
        self.assertEqual(list(report["routes"]), ["/v1/search"])
        search = report["routes"]["/v1/search"]
        self.assertEqual(search["upstream_calls"], 1)
        self.assertEqual(search["background_upstream_calls"], 3)
        self.assertEqual(search["cache_hit_ratio"], 0.5)
        self.assertEqual(search["cpu_samples"], 0)
        self.assertIsNone(search["cpu_ms_p95"])

    def test_legacy_report_has_no_background_count(self):
        rows = [
            point("summary", "summary", "legacy", 1, 3, 22, 3, 5, 720),
            point("/health", "route", "legacy", 1, 0, 0, 0, 0, 0, 0, -1, 0, -1, -1, 0),
        ]
        (report,) = READBACK["reports"](rows, dt.date(2026, 12, 3), dt.date(2026, 12, 4))
        self.assertEqual(report["routes"]["/health"]["invocations"], 1)
        self.assertIsNone(report["routes"]["/health"]["background_upstream_calls"])

    def test_retained_watch_reads_only_marked_summaries(self):
        marked = {**point("summary", "summary", "new", 1, 51, 1372715007, 3, 5, 720, 1122715007, 1122715007, 1, 5.9), "blob5": "v2"}
        unknown = {**point("summary", "summary", "first", 1, 51, 1372715007, 3, 5, 720, 1372715007, 0, 0, -1), "blob5": "v2"}
        shrunk = {**point("summary", "summary", "small", 1, 51, 9, 3, 5, 720, 9, -5, 1, -1), "blob5": "v2"}
        legacy = point("summary", "summary", "old", 1, 3, 22, 3, 5, 720, 0, 0, 0, 0)
        day = (dt.date(2026, 12, 3), dt.date(2026, 12, 4))
        (report,) = READBACK["reports"]([marked], *day)
        self.assertEqual(report["r2"]["retained_bytes"], 1122715007)
        self.assertEqual(report["r2"]["retained_growth_bytes"], 1122715007)
        self.assertEqual(report["r2"]["days_to_8gb"], 5.9)
        (report,) = READBACK["reports"]([unknown], *day)
        self.assertEqual(report["r2"]["retained_bytes"], 1372715007)
        self.assertIsNone(report["r2"]["retained_growth_bytes"])
        self.assertIsNone(report["r2"]["days_to_8gb"])
        (report,) = READBACK["reports"]([shrunk], *day)
        self.assertEqual(report["r2"]["retained_growth_bytes"], -5)
        (report,) = READBACK["reports"]([legacy], *day)
        self.assertIsNone(report["r2"]["retained_bytes"])
        self.assertIsNone(report["r2"]["days_to_8gb"])
