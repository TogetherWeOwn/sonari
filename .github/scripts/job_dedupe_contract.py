"""Verify dedupe against a disposable Worker built with load-fixtures.

Set DEDUPE_BASE_URL, TEST_SITE_SHA, DEDUPE_OWNER_API_KEY, DEDUPE_OTHER_API_KEY,
CLOUDFLARE_ACCOUNT_ID and DEDUPE_OBSERVABILITY_TOKEN for a fresh fixture site.
"""

import os
import time
from urllib.parse import urlsplit

from job_contract import Client, ContractError, JOB_ID, poll, require, signed_file, start
from load_test import simultaneous
from test_site_sweep import CF, http


TRACK = {"type": "track", "id": "709011", "quality": 6}
TRACK_ALIAS = {**TRACK, "id": "709021"}
ALBUM = {"type": "album", "id": "load903", "quality": 6}
ALBUM_ALIAS = {**ALBUM, "id": "load904"}
HEADER = {"Idempotency-Key": "fixture-replay"}


def create(api, key, payload, headers=None):
    job, _ = api.request("submit fixture job", "/v1/jobs", key, (202,),
                         payload=payload, send_headers=headers)
    require(JOB_ID.fullmatch(job.get("id", "")), "invalid fixture job ID")
    require("audio.example.invalid" not in str(job) and "fixture-user" not in str(job)
            and "fixture-app" not in str(job), "fixture credential or URL in job response")
    return job


def exercise(api, owner, other, measure):
    replies = simultaneous([(TRACK, HEADER)] * 4, lambda body, headers: create(api, owner, body, headers))
    job_id = replies[0]["id"]
    require(all(reply["id"] == job_id for reply in replies), "concurrent retries created multiple jobs")
    require(any(reply["status"] in ("queued", "running") for reply in replies),
            "fixture did not observe a job in flight")
    completed = poll(api, owner, job_id)
    measure("after_first_download", 1)

    require(create(api, owner, TRACK_ALIAS)["id"] == job_id, "stored ISRC alias created a new job")
    require(create(api, owner, TRACK, HEADER)["id"] == job_id, "completed retry changed the job ID")
    api.request("changed idempotent request", "/v1/jobs", owner, (409,), payload=TRACK_ALIAS,
                send_headers=HEADER, error="idempotency_conflict")
    signed_file(api, owner, other, completed)
    measure("after_stored_replays", 1)

    isolated = start(api, other, TRACK_ALIAS, send_headers=HEADER)
    require(isolated != job_id, "another credential received the owner's existing job")
    for path in (f"/v1/jobs/{job_id}", f"/v1/jobs/{job_id}/files"):
        api.request("other key cannot read owner job", path, other, (404,), error="not_found")
    api.request("anonymous request cannot replay", "/v1/jobs", None, (403,),
                payload=TRACK, send_headers=HEADER, error="forbidden")
    poll(api, other, isolated)
    measure("after_other_credential", 2)

    original, alias = simultaneous(
        [(ALBUM,), (ALBUM_ALIAS,)], lambda body: create(api, owner, body),
    )
    require(original["id"] == alias["id"] and alias["status"] in ("queued", "running"),
            "concurrent UPC aliases did not reuse an active job")
    album = poll(api, owner, original["id"])
    measure("after_album_aliases", 5)

    full_request = {**ALBUM, "id": album["catalog_id"]}
    subset_request = {**full_request, "track_ids": [album["tracks"][0]["track_id"]]}
    subset_id = start(api, owner, subset_request)
    require(subset_id != album["id"], "album subset reused the full job")
    poll(api, owner, subset_id)
    require(start(api, owner, subset_request) == subset_id, "stored album subset created a new job")
    require(start(api, owner, full_request) == album["id"], "full album reused a subset")
    measure("after_album_subset", 5)

    different_format = start(api, owner, {**TRACK, "quality": 7})
    require(different_format != job_id, "a different requested format reused the job")
    poll(api, owner, different_format)
    measure("after_other_format", 6)


def meter(api, account, token, sha):
    endpoint = urlsplit(api.base)
    require(endpoint.scheme == "https" and endpoint.netloc == endpoint.hostname
            and endpoint.hostname.startswith("ts-") and endpoint.hostname.endswith(".workers.dev"),
            "proof requires a disposable workers.dev site")
    script = endpoint.hostname.split(".")[0]
    health, _ = api.request("verify synthetic upstream", "/health", None, (200,))
    require(health.get("commit") == sha and health.get("upstream") == "load-fixtures",
            "unexpected fixture build or upstream")
    start_ms = time.time_ns() // 1_000_000

    def count(event, end_ms):
        status, body = http("POST", f"{CF}/accounts/{account}/workers/observability/telemetry/query",
                            token, {
            "queryId": "catalog-fixture-dedupe", "dry": True, "view": "calculations",
            "timeframe": {"from": start_ms, "to": end_ms},
            "parameters": {
                "filters": [{"key": key, "type": "string", "operation": "eq", "value": value}
                            for key, value in (("$metadata.service", script), ("event", event))],
                "calculations": [{"operator": "count"}],
            },
        })
        require(status == 200 and body.get("success") is True,
                f"Workers Observability query failed (HTTP {status})")
        rows = body["result"]["calculations"]
        counts = [int(group["value"] or 0) for row in rows for group in row["aggregates"]]
        return sum(counts)

    def measure(phase, expected):
        end_ms = time.time_ns() // 1_000_000
        # Allow logs from the pinned observation window to arrive before checking for extras.
        time.sleep(8)
        deadline = time.monotonic() + 60
        while True:
            signed = count("load_fixture_sign_fetch", end_ms)
            audio = count("load_fixture_audio_fetch", end_ms)
            if (signed >= expected and audio >= expected) or time.monotonic() >= deadline:
                break
            time.sleep(3)
        print(f"{phase} sign_fetches={signed} audio_fetches={audio}", flush=True)
        require(signed == audio == expected, f"unexpected upstream fetch count for {phase}")

    return measure


def main():
    api = Client(os.environ["DEDUPE_BASE_URL"])
    owner = os.environ["DEDUPE_OWNER_API_KEY"]
    measure = meter(api, os.environ["CLOUDFLARE_ACCOUNT_ID"],
                    os.environ["DEDUPE_OBSERVABILITY_TOKEN"], os.environ["TEST_SITE_SHA"])
    schema, _ = api.request("read deployed OpenAPI", "/v1/openapi.json", owner, (200,))
    api.error_codes = schema.get("x-error-codes", {})
    exercise(api, owner, os.environ["DEDUPE_OTHER_API_KEY"], measure)
    print("job dedupe contract passed", flush=True)


if __name__ == "__main__":
    try:
        main()
    except ContractError as error:
        raise SystemExit(str(error)) from None
