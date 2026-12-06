"""Rehearse playback contention through the queue and private R2 on a fixture site."""

import json
import re
import time
from urllib.parse import urlsplit

from job_contract import Client, ContractError, flac_comments, require, start


def exercise(base_url, sha, keys):
    owner, reader = keys
    api = Client(base_url)
    health, _ = api.request("verify synthetic upstream", "/health", None, (200,))
    require(health.get("commit") == sha and health.get("upstream") == "load-fixtures",
            "unexpected fixture build or upstream")
    spec, _ = api.request("verify API contract", "/v1/openapi.json", owner, (200,))
    api.error_codes = spec.get("x-error-codes", {})
    session, _ = api.request("seed fixture session", "/v1/session/status", owner, (200,))
    require(session.get("active") is True, "fixture session did not start")

    job = transfer(api, owner, 1, "signing conflict", "done", 2, "session_conflict", 25)
    verify_file(api, owner, reader, job)
    job = transfer(api, owner, 2, "CDN logout and credential renewal", "done", 2,
                   "session_conflict", 25)
    verify_file(api, owner, reader, job)
    transfer(api, owner, 3, "persistent CDN logout", "failed", 3, "session_conflict", 50)
    transfer(api, owner, 4, "unrecoverable signing logout", "failed", 1, "session_expired", 0)


def transfer(api, key, mode, label, expected_state, attempts, code, minimum_seconds):
    # The first simulated session occupies the account during the first attempt.
    # Its contention clears before the queue is allowed to try again.
    until_ms = time.time_ns() // 1_000_000 + 20_000
    track_id = str(until_ms * 10 + mode)
    began = time.monotonic()
    job_id = start(api, key, {"type": "track", "id": track_id, "quality": 6, "max_retries": 2})
    saw_deferred = False
    while time.monotonic() - began < 150:
        job, rid = api.request("poll " + label, f"/v1/jobs/{job_id}", key, (200,), quiet=True)
        tracks = job.get("tracks")
        require(job.get("id") == job_id and isinstance(tracks, list) and len(tracks) == 1
                and tracks[0].get("track_id") == track_id, f"{label} returned the wrong job rid={rid}")
        track = tracks[0]
        encoded = json.dumps(job)
        require(all(marker not in encoded for marker in (
            "fixture-private-diagnostic", "fixture-coexist-", "fixture-app", "audio.example.invalid",
        )), f"{label} leaked fixture credentials, URL or upstream diagnostics rid={rid}")
        if not saw_deferred and track["status"] == "queued" and track["last_error_code"] == code:
            saw_deferred = True
            if mode == 1:
                # Check after the usual two-second spacing between account transfers.
                time.sleep(3)
                api.request("account transfer cooldown", "/v1/tracks/700011/download?quality=6",
                            key, (503,), error="transfers_busy",
                            expect_headers={"Retry-After": re.compile(r"[6-9]|[1-9][0-9]+")})
        if job.get("status") in ("done", "failed"):
            elapsed = time.monotonic() - began
            actual_code = track["last_error_code"]
            known_code = actual_code if actual_code in api.error_codes else "none or unrecognized"
            require(job["status"] == expected_state and track["status"] == expected_state
                    and track["attempts"] == attempts and actual_code == code
                    and track["error"] == (code if expected_state == "failed" else None)
                    and job["failure_reason"] == track["error"],
                    f"{label} produced an unexpected outcome "
                    f"state={job['status']} last_error={known_code} rid={rid}")
            require(elapsed >= minimum_seconds and (attempts == 1 or saw_deferred),
                    f"{label} missed the required retry backoff rid={rid}")
            print(f"{label} {expected_state} {attempts} attempts {elapsed:.1f}s "
                  f"last_error={code} job={job_id} rid={rid}", flush=True)
            return job
        time.sleep(2)
    raise ContractError(f"{label} timed out job={job_id}")


def verify_file(api, owner, reader, job):
    listing = f"/v1/jobs/{job['id']}/files"
    result, _ = api.request("list recovered file", listing, owner, (200,))
    files = result.get("files", [])
    track = job["tracks"][0]
    require(len(files) == 1 and files[0].get("name") == track["file"],
            "recovered track file missing")
    link = urlsplit(files[0]["url"])
    require(link.scheme == "https" and link.netloc == api.host
            and link.path.startswith(listing + "/") and not link.fragment,
            "recovered file link points outside the fixture site")
    path = f"{link.path}?{link.query}"
    tags, _ = api.request("read recovered FLAC", path, owner, (200,), read=flac_comments)
    require(track["isrc"] in tags.get("ISRC", set()), "recovered FLAC missing its ISRC")
    for key in (None, reader):
        api.request("non-owner reads recovered FLAC", path, key, (403,), error="forbidden")
