"""Read Cloudflare launch metrics and publish a status for operations automation."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import re
import tempfile
import tomllib
from urllib.error import URLError
from urllib.parse import urlencode
from urllib.request import HTTPRedirectHandler, Request, build_opener


API = "https://api.cloudflare.com/client/v4"
WINDOW_MINUTES = 15
INGEST_DELAY_MINUTES = 2
THRESHOLDS = {
    "http_5xx_min_count": 3,
    "http_5xx_rate": 0.05,
    "dead_letter_depth": 1,
    "oldest_queued_seconds": 600,
    "session_expired": 1,
    "per_key_429": 20,
}
STATUS_QUERY = """query($zone: String!, $host: String!, $start: Time!, $end: Time!) {
  viewer { zones(filter: {zoneTag: $zone}) {
    httpRequestsAdaptiveGroups(limit: 600, filter: {
      clientRequestHTTPHost: $host,
      requestSource_in: ["eyeball", "edgeWorkerFetch", "orangeToOrange"],
      datetime_geq: $start, datetime_lt: $end
    }) { count dimensions { edgeResponseStatus } }
  } }
}"""
GROUP_LIMIT = 1000


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Unavailable(ValueError):
    """A stable reason code safe to put into the status file."""


def count(value):
    if type(value) is not int or value < 0:
        raise Unavailable("invalid_count")
    return value


def iso(date):
    return date.isoformat(timespec="seconds").replace("+00:00", "Z")


def token_from(path):
    for line in Path(path).read_text().splitlines():
        key, sep, value = line.removeprefix("export ").partition("=")
        if sep and key.strip() == "CLOUDFLARE_API_TOKEN" and value.strip():
            return value.strip().strip("'\"")
    raise Unavailable("missing_token")


def client(credentials):
    opener = build_opener(NoRedirect())

    def request(path, body=None):
        headers = {
            "Authorization": "Bearer " + token_from(credentials),
            "Content-Type": "application/json",
            "User-Agent": "CatalogLaunchAlerts/1.0",
        }
        data = None if body is None else json.dumps(body).encode()
        with opener.open(Request(API + path, data=data, headers=headers), timeout=12) as response:
            payload = json.load(response)
        if not isinstance(payload, dict) or payload.get("errors") or payload.get("success") is False:
            raise Unavailable("api_rejected")
        return payload

    return request


@dataclass(frozen=True)
class Target:
    hostname: str
    worker: str
    queue: str
    dead_letter_queue: str
    zone: str | None
    front_queues: tuple[str, ...] = ()

    @classmethod
    def from_config(cls, config, zone, test_hostname):
        if test_hostname:
            prefix = config["env"]["test-site"]["name"]
            match = re.fullmatch(rf"({re.escape(prefix)}-[a-z0-9]+)-api\.[a-z0-9-]+\.workers\.dev",
                                 test_hostname)
            if not match:
                raise Unavailable("invalid_test_site")
            site = match[1]
            return cls(test_hostname, f"{site}-api", f"{site}-jobs", f"{site}-jobs-dead", None,
                       (f"{site}-jobs-copy", f"{site}-jobs-live", f"{site}-jobs-live-2"))

        if not zone or not re.fullmatch(r"[a-f0-9]{32}", zone):
            raise Unavailable("invalid_zone_id")
        route, = config["routes"]
        # The transfer queue and the copy and live queues in front of it share one dead letter queue.
        producers = {p["binding"]: p["queue"] for p in config["queues"]["producers"]}
        consumer, = (c for c in config["queues"]["consumers"] if c["queue"] == producers["JOBS"])
        if not route["custom_domain"] or config["workers_dev"]:
            raise Unavailable("invalid_production_route")
        return cls(route["pattern"], config["name"], consumer["queue"], consumer["dead_letter_queue"], zone,
                   tuple(producers[name] for name in ("JOBS_COPY", "JOBS_LIVE", "JOBS_LIVE_2") if name in producers))


class Collector:
    def __init__(self, account, target, analytics, logs, start, end):
        self.prefix = f"/accounts/{account}"
        self.target = target
        self.analytics = analytics
        self.logs = logs
        self.start = start
        self.end = end

    def edge_http(self):
        payload = self.analytics("/graphql", {"query": STATUS_QUERY, "variables": {
            "zone": self.target.zone, "host": self.target.hostname,
            "start": iso(self.start), "end": iso(self.end),
        }})
        zone, = payload["data"]["viewer"]["zones"]
        rows = zone["httpRequestsAdaptiveGroups"]
        requests = sum(count(row["count"]) for row in rows)
        errors = sum(count(row["count"]) for row in rows
                     if 500 <= row["dimensions"]["edgeResponseStatus"] <= 599)
        return requests, errors

    def queue_metrics(self, name):
        rows = self.analytics(f"{self.prefix}/queues?{urlencode({'name': name})}")["result"]
        queue, = (row for row in rows if row["queue_name"] == name)
        queue_id = queue["queue_id"]
        if not re.fullmatch(r"[a-f0-9]{32}", queue_id):
            raise Unavailable("invalid_queue_id")
        return self.analytics(f"{self.prefix}/queues/{queue_id}/metrics")["result"]

    def queue_age(self):
        """The oldest wait in any queue: tracks enter the copy or live queue before the transfer queue."""
        return max(self.single_queue_age(name) for name in (self.target.queue, *self.target.front_queues))

    def single_queue_age(self, name):
        metrics = self.queue_metrics(name)
        depth = count(metrics["backlog_count"])
        if not depth:
            return 0
        timestamp = count(metrics["oldest_message_timestamp_ms"])
        now_ms = int(datetime.now(timezone.utc).timestamp() * 1000)
        if not 0 < timestamp <= now_ms:
            raise Unavailable("invalid_oldest_timestamp")
        return (now_ms - timestamp) // 1000

    def dead_letter_depth(self):
        return count(self.queue_metrics(self.target.dead_letter_queue)["backlog_count"])

    def log_counts(self, filters, group=None):
        params = {
            "filters": [{"key": "$metadata.service", "type": "string", "operation": "eq",
                         "value": self.target.worker}, *filters],
            "calculations": [{"operator": "count"}],
        }
        if group:
            params["groupBys"] = [{"type": group[1], "value": group[0]}]
        response = self.logs(f"{self.prefix}/workers/observability/telemetry/query", {
            "queryId": "catalog-launch-alerts",
            "dry": True,
            "view": "calculations",
            "aggregateMode": "aggregate",
            "limit": GROUP_LIMIT,
            "timeframe": {"from": int(self.start.timestamp() * 1000),
                          "to": int(self.end.timestamp() * 1000) - 1},
            "parameters": params,
        })["result"]
        calculation, = response["calculations"]
        rows = calculation["aggregates"]
        if (response["run"]["status"] != "COMPLETED" or calculation["calculation"] != "count"
                or len(rows) >= GROUP_LIMIT):
            raise Unavailable("incomplete_log_aggregation")
        return rows

    def session_rejections(self):
        """Logs where the store rejected the owner sign-in: the hourly keep-alive, a request or a track."""
        rows = self.log_counts([{"key": "error", "type": "string", "operation": "eq", "value": "session_expired"}])
        return count(rows[0]["value"]) if rows else 0

    def request_log_count(self):
        rows = self.log_counts([{"key": "status", "type": "number", "operation": "exists"}])
        if not rows:
            return 0
        row, = rows
        return count(row["value"])

    def test_http(self):
        rows = self.log_counts([{"key": "status", "type": "number", "operation": "exists"}],
                               group=("status", "number"))
        requests = sum(count(row["value"]) for row in rows)
        errors = sum(count(row["value"]) for row in rows if 500 <= int(group_value(row, "status")) <= 599)
        return requests, errors

    def per_key_429(self):
        rows = self.log_counts([
            {"key": "status", "type": "number", "operation": "eq", "value": 429},
            {"key": "key", "type": "string", "operation": "exists"},
        ], group=("key", "string"))
        return {str(group_value(row, "key")): count(row["value"]) for row in rows}


def group_value(row, field):
    group, = row["groups"]
    if group["key"] != field:
        raise Unavailable("unexpected_log_group")
    return group["value"]


def observe(read):
    try:
        return read(), None
    except Unavailable as error:
        return None, str(error)
    except URLError as error:
        return None, f"http_{error.code}" if hasattr(error, "code") else "api_unreachable"
    except (TimeoutError, OSError):
        return None, "api_unreachable"
    except (KeyError, TypeError, ValueError):
        return None, "invalid_api_response"


def collect(collector, started, version):
    readers = {
        "http": collector.edge_http if collector.target.zone else collector.test_http,
        "dead_letter_depth": collector.dead_letter_depth,
        "oldest_queued_seconds": collector.queue_age,
        "per_key_429": collector.per_key_429,
        "session_expired": collector.session_rejections,
    }
    if collector.target.zone:
        readers["request_logs"] = collector.request_log_count
    with ThreadPoolExecutor(max_workers=len(readers)) as pool:
        results = dict(zip(readers, pool.map(observe, readers.values()), strict=True))
    values = {name: result[0] for name, result in results.items()}
    errors = {name: result[1] for name, result in results.items() if result[1]}
    http = values.pop("http")
    log_count = values.pop("request_logs", None)
    missing_logs = errors.get("request_logs")
    if collector.target.zone and http and http[0] > 0 and log_count == 0:
        missing_logs = "no_request_logs_with_edge_traffic"
    if values["per_key_429"] == {} and missing_logs:
        errors["per_key_429"] = missing_logs
        values["per_key_429"] = None
    values["http_requests"], values["http_5xx"] = http if http is not None else (None, None)
    values["http_5xx_rate"] = http[1] / http[0] if http and http[0] else None
    breaches = evaluate(values)
    return {
        "event": "launch_alerts",
        "scheduled_at_ms": int(started.timestamp() * 1000),
        "version": version,
        "hostname": collector.target.hostname,
        "worker": collector.target.worker,
        "environment": "production" if collector.target.zone else "test-site",
        "window": {"from": iso(collector.start), "to": iso(collector.end)},
        "ok": not breaches and not errors,
        "breaches": breaches,
        "errors": errors,
        "metrics": values,
        "thresholds": THRESHOLDS,
    }


def evaluate(metrics):
    breaches = []
    rate = metrics["http_5xx_rate"]
    if (rate is not None and rate >= THRESHOLDS["http_5xx_rate"]
            and metrics["http_5xx"] >= THRESHOLDS["http_5xx_min_count"]):
        breaches.append("http_5xx_rate")
    for name in ("dead_letter_depth", "oldest_queued_seconds", "session_expired"):
        if metrics[name] is not None and metrics[name] >= THRESHOLDS[name]:
            breaches.append(name)
    if any(n >= THRESHOLDS["per_key_429"] for n in (metrics["per_key_429"] or {}).values()):
        breaches.append("per_key_429")
    return breaches


def publish(path, status):
    line = json.dumps(status, sort_keys=True, separators=(",", ":"), allow_nan=False)
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as handle:
        temp = Path(handle.name)
        try:
            # The progress mount is shared with the automation consumer.
            os.fchmod(handle.fileno(), 0o644)
            handle.write(line + "\n")
            handle.flush()
            os.replace(temp, path)
        finally:
            temp.unlink(missing_ok=True)
    print(line, flush=True)


def update_blockers(path, status, now):
    subject = f"Launch alerts for {status['hostname']}"
    existing = path.read_text().splitlines() if path.exists() else []
    prefix = f" | {subject} | "
    previous = next((line.split(prefix, 1)[1] for line in reversed(existing) if prefix in line), "")
    # A lead can acknowledge a row while the same measurement is still breached.
    # Re-arm only after the collector has measured recovery.
    incident = previous.startswith("BLOCKED:")
    breaches = status["breaches"]
    if breaches and not incident:
        environment = "Synthetic test breach" if status["environment"] == "test-site" else "Production threshold breach"
        entry = (f"BLOCKED: {environment} ({', '.join(breaches)})"
                 " | NEEDS: Read the launch-alert status in progress/evidence/son-launch-alerts.")
    elif status["ok"] and incident:
        entry = "RESOLVED: Launch metrics returned below their thresholds."
    else:
        return
    with path.open("a") as handle:
        handle.write(f"- {iso(now)}{prefix}{entry}\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker-config", type=Path, required=True)
    parser.add_argument("--analytics-credentials", required=True, help="Account Analytics and Queues Read token file")
    parser.add_argument("--logs-credentials", required=True, help="Workers Observability Read token file")
    parser.add_argument("--revision", required=True, help="Full commit SHA of the installed checker")
    parser.add_argument("--account-id", required=True)
    parser.add_argument("--zone-id")
    parser.add_argument("--test-site", help="Fully qualified hostname of an isolated workers.dev test site")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--blockers", type=Path, help="Lead tick blocker ledger")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-f0-9]{32}", args.account_id):
        parser.error("invalid account ID")
    if not re.fullmatch(r"[a-f0-9]{40}", args.revision):
        parser.error("invalid checker revision")
    try:
        target = Target.from_config(tomllib.loads(args.worker_config.read_text()), args.zone_id, args.test_site)
    except (OSError, KeyError, TypeError, ValueError):
        parser.exit(2, "Invalid launch-alert target configuration\n")

    started = datetime.now(timezone.utc)
    end = started.replace(second=0, microsecond=0) - timedelta(minutes=INGEST_DELAY_MINUTES)
    start = end - timedelta(minutes=WINDOW_MINUTES)
    collector = Collector(args.account_id, target, client(args.analytics_credentials),
                          client(args.logs_credentials), start, end)
    status = collect(collector, started, args.revision)
    publish(args.output, status)
    if args.blockers:
        update_blockers(args.blockers, status, started)
    return 2 if status["errors"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
