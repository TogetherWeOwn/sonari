#!/usr/bin/env python3
"""Print daily cost reports from the Worker deployment's Analytics Engine dataset."""

import argparse
import datetime as dt
import json
import os
from pathlib import Path
import re
import sys
import tomllib
import urllib.error
import urllib.request

CONFIG = Path(__file__).resolve().parents[1] / "workers/api/wrangler.toml"
ROUTE_FIELDS = (
    "invocations", "upstream_calls", "cache_lookups", "cache_hits",
    "r2_class_a_ops", "r2_class_b_ops", "r2_bytes_written", "cache_hit_ratio",
    "cpu_samples", "cpu_ms_p50", "cpu_ms_p95", "background_upstream_calls",
)
R2_FIELDS = ("objects", "stored_bytes", "class_a_ops", "class_b_ops", "bytes_written")
# Summary points marked "v2" also carry the retained-audio watch in doubles 7-10.


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def production_dataset():
    config = tomllib.loads(CONFIG.read_text())
    return next(
        entry["dataset"]
        for entry in config["analytics_engine_datasets"]
        if entry["binding"] == "COST_DAILY"
    )


def query(dataset, start, end):
    account = os.environ.get("CLOUDFLARE_ACCOUNT_ID", "")
    token = os.environ.get("CLOUDFLARE_API_TOKEN", "")
    if not re.fullmatch(r"[a-fA-F0-9]{32}", account) or not re.fullmatch(r"[\w-]+", token, re.ASCII):
        raise SystemExit("Set CLOUDFLARE_ACCOUNT_ID and a Cloudflare Analytics Engine read token")
    if not re.fullmatch(r"[a-zA-Z_][a-zA-Z0-9_]*", dataset):
        raise SystemExit("Invalid dataset in Worker configuration")
    columns = ", ".join(f"double{i}" for i in range(1, len(ROUTE_FIELDS) + 1))
    sql = f"""
        SELECT timestamp, blob1, blob2, blob3, blob4, blob5, {columns}
        FROM {dataset}
        WHERE timestamp >= toDateTime('{start} 00:00:00')
          AND blob1 >= '{start}' AND blob1 < '{end}'
        ORDER BY timestamp DESC
        LIMIT 10000
        FORMAT JSON
    """
    request = urllib.request.Request(
        f"https://api.cloudflare.com/client/v4/accounts/{account}/analytics_engine/sql",
        data=sql.encode(),
        headers={"Authorization": f"Bearer {token}", "Content-Type": "text/plain"},
    )
    try:
        with urllib.request.build_opener(NoRedirect()).open(request, timeout=30) as response:
            return json.load(response)["data"]
    except urllib.error.HTTPError as error:
        error.close()
        raise SystemExit(f"Analytics Engine read failed (HTTP {error.code})") from None
    except (OSError, ValueError, KeyError):
        raise SystemExit("Analytics Engine returned no usable response") from None


def numbers(row, fields, first=1):
    return {
        field: None if (value := row[f"double{i}"]) < 0 else value
        for i, field in enumerate(fields, first)
    }


def retained_watch(summary):
    # Earlier summaries have no watch, and Analytics Engine reads absent columns as zero.
    if summary.get("blob5") != "v2":
        return {"retained_bytes": None, "retained_growth_bytes": None, "days_to_8gb": None}
    # Growth can be negative, so double9 flags whether double8 is known.
    return {
        "retained_bytes": None if summary["double7"] < 0 else summary["double7"],
        "retained_growth_bytes": summary["double8"] if summary["double9"] else None,
        "days_to_8gb": None if summary["double10"] < 0 else summary["double10"],
    }


def reports(rows, start, end):
    # The query supplies newest rows first. A cron retry replaces the report,
    # including any rows omitted by the later run.
    by_day = {}
    for row in rows:
        by_day.setdefault(row["blob1"], []).append(row)
    day = start
    while day < end:
        stamp = day.isoformat()
        points = by_day.get(stamp, [])
        summary = next((point for point in points if point["blob3"] == "summary"), None)
        if summary is None:
            yield {"day": stamp, "status": "missing"}
        else:
            routes = {}
            for point in points:
                if point["blob3"] == "route" and point["blob4"] == summary["blob4"]:
                    # Analytics Engine defaults unused numeric columns to zero.
                    fields = ROUTE_FIELDS if point.get("blob5") == "v2" else ROUTE_FIELDS[:-1]
                    activity = numbers(point, fields)
                    activity.setdefault("background_upstream_calls", None)
                    routes.setdefault(point["blob2"], activity)
            r2 = numbers(summary, R2_FIELDS, first=2)
            r2.update(retained_watch(summary))
            yield {
                "day": stamp,
                "routes_complete": bool(summary["double1"]),
                "r2": r2,
                "routes": routes,
            }
        day += dt.timedelta(days=1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--days", type=int, default=7, help="completed UTC days, 1–90")
    args = parser.parse_args()
    if not 1 <= args.days <= 90:
        parser.error("--days must be in 1–90")
    end = dt.datetime.now(dt.timezone.utc).date()
    start = end - dt.timedelta(days=args.days)
    for report in reports(query(production_dataset(), start, end), start, end):
        print(json.dumps(report, sort_keys=True))


if __name__ == "__main__":
    sys.exit(main())
