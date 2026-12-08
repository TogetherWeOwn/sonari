"""Bounded load against an exact, fixture-only workers.dev deployment."""

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from dataclasses import dataclass
from http.client import HTTPException, HTTPSConnection
import json
import math
import secrets
from threading import Barrier
import time
from urllib.parse import urlsplit

from job_contract import JOB_ID, RID, ContractError, obj, read_json, require
from test_site_sweep import CF, http


CAPS = (2, 1, 1)
LABELS = ("owner", "load-a", "load-b")
TRACKS = 3
WAVES = 5
FILE_BURST = 60
FRESH_RATE_WINDOW_SECONDS = 61
# The fixture ledger fails each track's first upload checkpoint on this album.
FAULT_ALBUM = "load990"
FAULT_TRACKS = 16
LEDGER_UNAVAILABLE = "job_ledger_unavailable"


@dataclass(frozen=True)
class Reply:
    status: int
    body: dict
    headers: dict
    milliseconds: float

    def error_code(self):
        code = obj(self.body.get("error")).get("code") or self.headers.get("error_code")
        return code if isinstance(code, str) else "unknown"

    def check(self, status, code=None):
        require(self.status == status and (code is None or self.error_code() == code),
                f"Expected HTTP {status} {code or ''}, got {self.status} rid={self.headers['rid']}")


def nearest_rank(values, percentile):
    return round(sorted(values)[math.ceil(len(values) * percentile) - 1], 2)


def summarize(replies):
    latency = [reply.milliseconds for reply in replies]
    return {
        "requests": len(replies),
        "http": dict(Counter(reply.status for reply in replies)),
        "errors": dict(Counter(reply.error_code() for reply in replies if reply.status >= 400)),
        "wall_ms_p50": nearest_rank(latency, 0.50),
        "wall_ms_p95": nearest_rank(latency, 0.95),
    }


def simultaneous(calls, fn):
    """Release every caller from the same barrier, including the first connection."""
    gate = Barrier(len(calls), timeout=15)

    def invoke(args):
        gate.wait()
        return fn(*args)

    with ThreadPoolExecutor(max_workers=len(calls)) as pool:
        return list(pool.map(invoke, calls))


class Client:
    def __init__(self, base, expected_script, keys):
        parsed = urlsplit(base)
        parts = (parsed.hostname or "").split(".")
        require(parsed.scheme == "https" and parsed.netloc == parsed.hostname
                and parsed.path in ("", "/") and not parsed.query and not parsed.fragment
                and len(parts) == 4 and parts[0] == expected_script
                and parts[-2:] == ["workers", "dev"],
                "Load target must be the generated workers.dev fixture site")
        self.host = parsed.hostname
        self.keys = keys

    def request(self, key, path, method="GET", payload=None):
        with self.connect() as connection:
            return self.request_on(connection, key, path, method, payload)

    def connect(self):
        return closing(HTTPSConnection(self.host, timeout=30))

    def request_on(self, connection, key, path, method="GET", payload=None):
        headers = {"User-Agent": "catalog-fixture-load/1"}
        if key is not None:
            headers["Authorization"] = f"Bearer {self.keys[key]}"
        if payload is not None:
            headers["Content-Type"] = "application/json"
        started = time.monotonic()
        try:
            connection.request(method, path, json.dumps(payload) if payload else None, headers)
            response = connection.getresponse()
            ray = response.getheader("CF-Ray") or ""
            rid = response.getheader("X-Request-Id") or ray
            require(RID.fullmatch(rid), "Missing request ID")
            return Reply(
                response.status, {} if method == "HEAD" else read_json(response),
                {"rid": rid, "bytes": response.getheader("Content-Length"),
                 "type": response.getheader("Content-Type"), "retry": response.getheader("Retry-After"),
                 "colo": ray.rpartition("-")[2], "error_code": response.getheader("X-Error-Code")},
                (time.monotonic() - started) * 1_000,
            )
        except (OSError, HTTPException, ValueError):
            # Socket errors can include the path, which may contain a file signature.
            raise ContractError(f"{method} transport failed") from None

    def verify_fixture(self, sha):
        reply = self.request(None, "/health")
        reply.check(200)
        require(reply.body.get("ok") is True and reply.body.get("commit") == sha
                and reply.body.get("upstream") == "load-fixtures", "Fixture build marker or SHA missing")
        self.request(None, "/v1/search?q=fixture&type=track").check(401, "unauthorized")


def catalog_burst(client):
    calls = [(key, path) for key in range(len(CAPS)) for i in range(9) for path in (
        f"/v1/search?type=track&q=fixture-{key}-{i}",
        f"/v1/match?isrc=ZZTST2600101&duration={120 + key * 9 + i}",
    )]
    replies = simultaneous(calls, client.request)
    for (_, path), reply in zip(calls, replies, strict=True):
        reply.check(200)
        items = reply.body.get("items") or []
        field = "track_id" if path.startswith("/v1/match?") else "id"
        require(items and items[0].get(field) == "700011", "Wrong catalog fixture")
    return summarize(replies)


def create_wave(client, wave):
    calls = []
    counts = (10, 5, 5) if wave == 0 else tuple(cap + 1 for cap in CAPS)
    for key, attempts in enumerate(counts):
        for _ in range(attempts):
            album = f"load{wave * 20 + len(calls) + 1:03}"
            calls.append((key, "/v1/jobs", "POST", {"type": "album", "id": album, "quality": 6}))
    replies = simultaneous(calls, client.request)
    accepted = []
    by_key = {label: Counter() for label in LABELS}
    for (key, _, _, payload), reply in zip(calls, replies, strict=True):
        if reply.status == 202:
            job = reply.body.get("id", "")
            require(JOB_ID.fullmatch(job) and reply.body.get("catalog_id") == payload["id"]
                    and reply.body.get("progress", {}).get("tracks_total") == TRACKS,
                    "Unexpected admitted job")
            accepted.append((key, job))
            by_key[LABELS[key]]["accepted"] += 1
        else:
            reply.check(429, "jobs_in_flight_limit")
            by_key[LABELS[key]]["in_flight_429"] += 1
    for label, cap in zip(LABELS, CAPS, strict=True):
        require(by_key[label]["accepted"] == cap and by_key[label]["in_flight_429"] > 0,
                f"Wave {wave + 1} did not enforce cap {cap} for {label}: {dict(by_key[label])}")
    return accepted, summarize(replies) | {"by_key": by_key}


def check_status(reply):
    reply.check(200)
    state = reply.body.get("status")
    require(state in ("queued", "running", "done"), f"Unexpected job state {state!r}")
    require(reply.body.get("progress", {}).get("tracks_failed") == 0, "A fixture track failed")
    return state


def status_burst(client, jobs):
    # Balance duplicates across keys while all four jobs are still in flight.
    calls = [(key, f"/v1/jobs/{job}") for key, job in jobs
             for _ in range(6 // CAPS[key])]
    replies = simultaneous(calls, client.request)
    states = Counter(map(check_status, replies))
    require(states["queued"] + states["running"] > 0, "No live queue backlog observed")
    return summarize(replies) | {"job_states": states}


def wait_for_jobs(client, jobs):
    pending = {(key, f"/v1/jobs/{job}") for key, job in jobs}
    terminal = []
    replies = []
    deadline = time.monotonic() + 180
    while pending:
        require(time.monotonic() < deadline, f"{len(pending)} jobs did not finish in 180 seconds")
        calls = sorted(pending)
        batch = simultaneous(calls, client.request)
        replies.extend(batch)
        for (key, path), reply in zip(calls, batch, strict=True):
            if reply.status == 429:
                reply.check(429, "rate_limit_exceeded")
                continue
            if check_status(reply) == "done":
                progress = reply.body["progress"]
                require(progress["tracks_done"] == TRACKS and progress["files"] == TRACKS
                        and progress["bytes"] > 0, "Completed album missing output")
                terminal.append((key, reply.body))
                pending.remove((key, path))
        if pending:
            time.sleep(5)
    return terminal, replies


def job_peaks(terminal):
    """Check all actual job lifetimes, independent of how fast the clients received 202s."""
    counts = dict.fromkeys(LABELS, 0)
    peaks = dict.fromkeys(LABELS, 0)
    changes = []
    seen = set()
    for key, job in terminal:
        require(job["id"] not in seen and job["finished_at_ms"] > job["created_at_ms"],
                "Duplicate job or inconsistent job lifetime")
        seen.add(job["id"])
        changes.extend(((job["created_at_ms"], 1, key), (job["finished_at_ms"], -1, key)))
    for _, delta, key in sorted(changes):
        label = LABELS[key]
        counts[label] += delta
        peaks[label] = max(peaks[label], counts[label])
    require(list(peaks.values()) == list(CAPS) and not any(counts.values()),
            f"Unexpected overlap across job lifetimes: {peaks}")
    return peaks


def files_burst(client, terminal):
    calls = [(key, f"/v1/jobs/{job['id']}/files") for key, job in terminal]
    lists = simultaneous(calls, client.request)
    heads = []
    expected = []
    for (key, path), reply in zip(calls, lists, strict=True):
        reply.check(200)
        files = reply.body.get("files", [])
        require(len(files) == TRACKS, "File list missing output")
        for file in files:
            url = urlsplit(file["url"])
            require(url.scheme == "https" and url.netloc == client.host
                    and url.path == f"{path}/{file['name']}" and url.query and not url.fragment,
                    "Invalid signed file target")
            heads.append((key, f"{url.path}?{url.query}", "HEAD"))
            expected.append(str(file["bytes"]))
    require(len(heads) == FILE_BURST, "Wrong number of file HEADs")
    replies = simultaneous(heads, client.request)
    for size, head in zip(expected, replies, strict=True):
        head.check(200)
        require(head.headers["bytes"] == size and head.headers["type"] == "audio/flac",
                "HEAD metadata disagrees with the file list")
    key, path, method = heads[-1]
    client.request((key + 1) % len(CAPS), path, method).check(403)
    return {"lists": summarize(lists), "heads": summarize(replies), "cross_key_head": 403}


def ledger_fault_album(client):
    """A ledger restart mid-album must not cost any track its first pass."""
    created = client.request(0, "/v1/jobs", "POST", {"type": "album", "id": FAULT_ALBUM, "quality": 6})
    created.check(202)
    job = created.body.get("id", "")
    require(JOB_ID.fullmatch(job)
            and created.body.get("progress", {}).get("tracks_total") == FAULT_TRACKS,
            "Unexpected fault album job")
    deadline = time.monotonic() + 300
    while True:
        require(time.monotonic() < deadline, "Fault album did not finish in 300 seconds")
        time.sleep(5)
        reply = client.request(0, f"/v1/jobs/{job}")
        if reply.status == 429:
            reply.check(429, "rate_limit_exceeded")
            continue
        reply.check(200)
        if reply.body.get("status") not in ("queued", "running"):
            break
    body = reply.body
    tracks = body.get("tracks") or []
    require(body.get("status") == "done" and len(tracks) == FAULT_TRACKS and all(
        track.get("status") == "done" and track.get("attempts") == 1
        and track.get("retry_count") == 0 and track.get("last_error_code") == LEDGER_UNAVAILABLE
        for track in tracks), "Fault album did not finish every track on its first pass")
    # Each track logs its failed delivery and its successful one.
    return {"job": job, "tracks": len(tracks), "track_deliveries": 2 * len(tracks),
            "wall_ms": body["finished_at_ms"] - body["created_at_ms"]}


def rate_probe(client):
    # Reuse a connection to one edge during the rate window. The separate
    # catalog burst still tests concurrency across independent connections.
    nonce = secrets.token_hex(4)
    path = f"/v1/search?type=track&q=rate-{nonce}"
    hot = []
    started = time.monotonic()
    with client.connect() as connection:
        for _ in range(120):
            if hot and time.monotonic() - started >= 45:
                break
            reply = client.request_on(connection, 0, path)
            hot.append(reply)
            if reply.status == 429:
                reply.check(429, "rate_limit_exceeded")
                require(reply.headers["retry"] == "60", "Wrong request-rate Retry-After")
                break
            reply.check(200)
            time.sleep(0.15)
        control = client.request_on(connection, 1, path)
        control.check(200)
    return {"hot_key": summarize(hot), "control_key": summarize([control]),
            "by_colo": Counter(reply.headers["colo"] for reply in [*hot, control]),
            "wall_seconds": round(time.monotonic() - started, 2)}


def run(client, sha, report):
    client.verify_fixture(sha)
    started = time.monotonic()
    report["minute_rate_burst"] = rate_probe(client)
    require(report["minute_rate_burst"]["hot_key"]["http"].get(429, 0) > 0,
            "Hot key never saw a request-rate 429")
    time.sleep(FRESH_RATE_WINDOW_SECONDS)
    # Seed the empty KV session once. The job waves test the maintained session,
    # while telemetry still checks for any write errors throughout the run.
    session = client.request(0, "/v1/session/status")
    session.check(200)
    require(session.body.get("active") is True, "Fixture session status not healthy")
    report["session_warmup"] = summarize([session])
    report["catalog"] = catalog_burst(client)
    # The job admission burst must measure the job cap independently of the
    # request-rate bucket. Let the catalog window expire and KV propagate.
    time.sleep(FRESH_RATE_WINDOW_SECONDS)
    report["waves"] = []
    terminal, polls = [], []
    for wave in range(WAVES):
        jobs, stats = create_wave(client, wave)
        report["waves"].append(stats)
        if wave == 0:
            report["status_burst"] = status_burst(client, jobs)
        finished, replies = wait_for_jobs(client, jobs)
        terminal.extend(finished)
        polls.extend(replies)
        print(f"wave {wave + 1}: {len(finished)} albums finished", flush=True)
    require(len(terminal) == 20, "Expected 20 completed jobs")
    report["jobs"] = {
        "completed": len(terminal), "tracks": len(terminal) * TRACKS,
        "peak_by_key": job_peaks(terminal),
        "wall_ms_p50": nearest_rank([job["finished_at_ms"] - job["created_at_ms"]
                                    for _, job in terminal], 0.50),
        "wall_ms_p95": nearest_rank([job["finished_at_ms"] - job["created_at_ms"]
                                    for _, job in terminal], 0.95),
    }
    report["polling"] = summarize(polls)
    # Give the file burst a fresh rate-limit window, independent of status polls.
    time.sleep(FRESH_RATE_WINDOW_SECONDS)
    report["files"] = files_burst(client, terminal)
    time.sleep(FRESH_RATE_WINDOW_SECONDS)
    report["ledger_fault"] = ledger_fault_album(client)
    report["jobs"]["track_deliveries"] = (report["jobs"]["tracks"]
                                          + report["ledger_fault"]["track_deliveries"])
    report["wall_seconds"] = round(time.monotonic() - started, 2)


def telemetry(account, token, script, start, end, cpulimit, track_count):
    def where(key, value):
        return {"key": key, "type": "string", "operation": "eq", "value": value}

    def query(view, filters, parameters=None, **options):
        status, body = http("POST", f"{CF}/accounts/{account}/workers/observability/telemetry/query", token, {
            "queryId": "catalog-fixture-load", "dry": True, "view": view,
            "timeframe": {"from": start, "to": end},
            **options,
            "parameters": {
                "filters": [where("$metadata.service", script), *filters],
                **(parameters or {}),
            },
        })
        require(status == 200 and body.get("success") is True,
                f"Workers Observability query failed (HTTP {status})")
        return body["result"]

    def aggregate(filters, calculations):
        result = {}
        for row in query("calculations", filters, {"calculations": calculations})["calculations"]:
            groups = row["aggregates"]
            require(len(groups) <= 1, "Unexpected telemetry groups")
            result[row["calculation"]] = groups[0] if groups else {}
        return result

    def cpu(handler):
        field = "cpu_time_ms"
        filters = [where("cloudflare.handler_type", handler),
                   {"key": field, "type": "number", "operation": "exists"}]
        if handler == "fetch":
            # The ledger's internal /command fetch spans share this script name.
            filters.append({"key": "url.path", "type": "string", "operation": "regex",
                            "value": "^/(health$|v1/)"})
        rows = aggregate(filters,
                         [{"operator": op, "key": field, "keyType": "number"}
                          for op in ("median", "p95")])
        p50, p95 = (rows.get(f"{op}({field})", {}) for op in ("median", "p95"))
        return {"samples": p50.get("count", 0), "p50": p50.get("value"), "p95": p95.get("value")}

    def count(event):
        rows = aggregate([where("event", event)], [{"operator": "count"}])
        return int(rows.get("count", {}).get("value") or 0)

    def batches():
        field = "batch_size"
        rows = aggregate([where("event", "load_queue_batch")],
                         [{"operator": "count"},
                          *({"operator": op, "key": field, "keyType": "number"}
                            for op in ("sum", "max"))])
        return {"batches": int(rows.get("count", {}).get("value") or 0),
                "messages": int(rows.get(f"sum({field})", {}).get("value") or 0),
                "max_batch_size": int(rows.get(f"max({field})", {}).get("value") or 0)}

    def transfers():
        # A track log is emitted when storage finishes. Subtract the storage
        # duration to estimate its start from the same clock. A transfer hands its
        # job copy to the copy queue, whose own log for the track is not a transfer.
        result = query("events", [where("event", "job_track"), where("queue", "transfer")],
                       limit=track_count + 1)
        rows = result["events"]["events"]
        times = sorted((row["timestamp"] - row["source"]["ms"], row["timestamp"]) for row in rows)
        adjacent = list(zip(times, times[1:]))
        return {
            "tracks": len(times),
            "min_start_gap_ms": min((start_b - start_a for (start_a, _), (start_b, _) in adjacent),
                                    default=None),
            "overlapping_transfers": sum(start_b < end_a for (_, end_a), (start_b, _) in adjacent),
        }

    for attempt in range(5):
        if attempt:
            time.sleep(15)
        result = {
            "cpu_limit_ms": cpulimit,
            "cpu_ms": {handler: cpu(handler) for handler in ("fetch", "queue")},
            "queue": batches() | transfers() | {"pace_retries": count("load_queue_backpressure")},
            "fixture_logins": count("load_fixture_login"),
            "kv_write_errors": count("session_cache_write"),
        }
        if (all(cpu["samples"] for cpu in result["cpu_ms"].values())
                and result["queue"]["tracks"] >= track_count
                and result["queue"]["batches"] >= track_count and result["fixture_logins"]):
            break
    return result


def verify_telemetry(result, track_count):
    queue = result["queue"]
    require(queue["tracks"] == track_count <= queue["batches"] == queue["messages"]
            and queue["max_batch_size"] == 1 and queue["overlapping_transfers"] == 0,
            "Queue telemetry did not confirm one-message batches and serial transfers")
    require(result["fixture_logins"] > 0 and result["kv_write_errors"] == 0,
            "KV telemetry did not confirm a cold synthetic login without write errors")
    for handler, cpu in result["cpu_ms"].items():
        require(cpu["samples"] > 0 and cpu["p50"] is not None and cpu["p95"] is not None
                and 0 <= cpu["p50"] <= cpu["p95"] <= result["cpu_limit_ms"],
                f"Missing or over-budget CPU samples for {handler}")
