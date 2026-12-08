"""Exercise the generic job API against a disposable, credentialed test site."""

from contextlib import closing
from datetime import datetime
import hmac
from http.client import HTTPException, HTTPSConnection
import json
import re
import time
from urllib.parse import parse_qs, urlencode, urlsplit


# Small, known catalog fixtures. Write both jobs at CD quality to bound transfer size.
ISRC = "USQX91300101"
UPC = "0724389721157"
RID = re.compile(r"[A-Za-z0-9-]{1,128}")
JOB_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
CATALOG_ID = re.compile(r"[A-Za-z0-9]{1,64}")
FLAC_NAME = re.compile(r"(?:[0-9]{2,3}-[0-9]{2,3}|track-[0-9]{3})\.flac")
MAX_BODY = 1 << 20
POLL_SECONDS = 10


class ContractError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise ContractError(message)


def obj(value):
    return value if isinstance(value, dict) else {}


def read_json(response):
    raw = response.read(MAX_BODY + 1)
    require(len(raw) <= MAX_BODY, "response exceeded the JSON size limit")
    try:
        return obj(json.loads(raw))
    except (ValueError, UnicodeError):
        return {}


def flac_comments(response):
    """Read only the metadata needed to prove a tagged FLAC is actually served."""
    require(response.read(4) == b"fLaC", "file did not start with a FLAC header")
    remaining = 8 * MAX_BODY
    while remaining >= 4:
        header = response.read(4)
        require(len(header) == 4, "truncated FLAC metadata header")
        size = int.from_bytes(header[1:], "big")
        remaining -= 4 + size
        require(remaining >= 0, "FLAC metadata exceeded the size limit")
        block = response.read(size)
        require(len(block) == size, "truncated FLAC metadata block")
        if header[0] & 127 == 4:
            return vorbis_comments(block)
        if header[0] & 128:
            break
    raise ContractError("FLAC Vorbis comments missing")


def vorbis_comments(block):
    offset = 0

    def number():
        nonlocal offset
        require(offset + 4 <= len(block), "truncated FLAC Vorbis comments")
        value = int.from_bytes(block[offset:offset + 4], "little")
        offset += 4
        return value

    def string():
        nonlocal offset
        size = number()
        require(offset + size <= len(block), "truncated FLAC Vorbis comment")
        value = block[offset:offset + size].decode("utf-8", errors="replace")
        offset += size
        return value

    string()  # Vendor string.
    tags = {}
    for _ in range(number()):
        name, _, value = string().partition("=")
        tags.setdefault(name.upper(), set()).add(value)
    return tags


class Client:
    def __init__(self, base):
        self.base = base
        self.host = urlsplit(base).netloc
        self.error_codes = {}

    def request(self, label, path, key, expected, *, payload=None, error=None,
                read=read_json, quiet=False, method=None, send_headers=None, expect_headers=None):
        headers = {"User-Agent": "catalog-job-contract/1.0"}
        if key is not None:
            headers["Authorization"] = f"Bearer {key}"
        if payload is not None:
            headers["Content-Type"] = "application/json"
        headers.update(send_headers or {})
        method = method or ("POST" if payload is not None else "GET")
        try:
            with closing(HTTPSConnection(self.host, timeout=30)) as connection:
                connection.request(
                    method, path,
                    body=json.dumps(payload) if payload is not None else None, headers=headers,
                )
                response = connection.getresponse()
                worker_rid = response.getheader("X-Request-Id") or ""
                rid = worker_rid or response.getheader("CF-Ray") or ""
                rid = rid if RID.fullmatch(rid) else "missing"
                status = response.status
                if not quiet or status not in expected:
                    print(f"{label} HTTP {status} rid={rid}", flush=True)
                require(status in expected, f"{label} returned an unexpected HTTP status")
                require(rid != "missing", f"{label} returned no request ID")
                for header, value in (expect_headers or {}).items():
                    actual = response.getheader(header) or ""
                    matches = value.fullmatch(actual) if isinstance(value, re.Pattern) else actual == value
                    require(matches, f"{label} returned the wrong {header}")
                if status < 400:
                    return (read(response) if read else None), rid
                require(worker_rid == rid, f"{label} returned no Worker request ID")
                body = self.check_error(label, response, method, error, rid)
                return body, rid
        except (OSError, HTTPException, ValueError):
            # Never include response bodies, signed paths, headers, or socket exceptions.
            raise ContractError(f"{label} request failed") from None

    def check_error(self, label, response, method, expected, rid):
        body = {}
        if method == "HEAD":
            require(response.read(1) == b"", f"{label} returned a HEAD body")
            code = response.getheader("X-Error-Code")
        else:
            require((response.getheader("Content-Type") or "").split(";")[0] == "application/json",
                    f"{label} returned a non-JSON error")
            body = read_json(response)
            details = obj(body.get("error"))
            require(body.keys() == {"error"}
                    and details.keys() == {"code", "message", "retryable", "request_id"}
                    and isinstance(details["message"], str) and details["message"].strip()
                    and type(details["retryable"]) is bool and details["request_id"] == rid,
                    f"{label} returned an invalid error envelope")
            code = details["code"]
        require(isinstance(code, str) and (expected is None or code == expected),
                f"{label} returned the wrong error code")
        entry = self.error_codes.get(code, {})
        require(response.status in entry.get("statuses", []),
                f"{label} returned an undocumented error code or status")
        if method != "HEAD":
            require(details["retryable"] is entry.get("retryable") and details["message"] == entry.get("meaning"),
                    f"{label} returned error details that differ from OpenAPI")
        if response.status in (429, 503):
            delay = response.getheader("Retry-After") or ""
            require(re.fullmatch(r"[1-9][0-9]*", delay) is not None,
                    f"{label} returned an invalid Retry-After")
        return body


def verify_errors(api, owner):
    spec, _ = api.request("private OpenAPI", "/v1/openapi.json", owner, (200,))
    api.error_codes = obj(spec.get("x-error-codes"))
    require(api.error_codes and obj(spec.get("paths")), "OpenAPI is missing its error catalog or paths")

    for template, operations in spec["paths"].items():
        if template == "/health":
            continue
        path = template.replace("{id}", "00000000-0000-4000-8000-000000000000").replace("{name}", "01-01.flac")
        for method, operation in operations.items():
            owner_required = operation["x-access"] in ("owner", "download")
            status, code = (403, "forbidden") if owner_required else (401, "unauthorized")
            api.request(f"anonymous {method.upper()} {template}", path, None, (status,),
                        error=code, method=method.upper(),
                        expect_headers={"WWW-Authenticate": "Bearer"} if status == 401 else None)

    api.request("unsupported health method", "/health", None, (405,), method="POST",
                error="method_not_allowed", expect_headers={"Allow": "GET"})
    api.request("HEAD on a GET-only route", "/health", None, (405,), method="HEAD",
                error="method_not_allowed", expect_headers={"Allow": "GET"})
    api.request("unknown path without a key", "/unknown-contract-path", None, (401,), error="unauthorized")
    api.request("unknown path with a key", "/unknown-contract-path", owner, (404,), error="not_found")
    api.request("missing search query", "/v1/search", owner, (400,), error="invalid_search_query")
    batch, rid = api.request("invalid batch lookups", "/v1/match/batch", owner, (200,),
                             payload={"items": [{"isrc": "invalid"}, {"upc": "invalid"}]})
    require(batch.get("items") == [
        {"error": {"code": code, "message": api.error_codes[code]["meaning"],
                   "retryable": False, "request_id": rid}}
        for code in ("invalid_isrc", "invalid_upc")
    ], f"batch lookup errors differ from the HTTP error contract rid={rid}")
    api.request("duplicate pagination parameter", "/v1/search?q=fixture&limit=1&limit=2", owner, (400,),
                error="duplicate_query_parameter")
    api.request("unknown job field", "/v1/jobs", owner, (400,), payload={"unexpected": True},
                error="unknown_field")
    api.request("oversized job", "/v1/jobs", owner, (413,), payload={"id": "0" * 16384},
                error="body_too_large")
    for query, code in (("status=unknown", "invalid_job_status"), ("since=yesterday", "invalid_since"),
                        ("limit=101", "invalid_pagination"), ("cursor=invalid", "invalid_cursor")):
        api.request("invalid job listing filter", f"/v1/jobs?{query}", owner, (400,), error=code)


def wait_for_status(client, label, path, key, status, *, error=None):
    deadline = time.monotonic() + 120
    while True:
        try:
            _, rid = client.request(label, path, key, (status,), error=error, quiet=True)
        except ContractError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(5)
        else:
            print(f"{label} HTTP {status} rid={rid}", flush=True)
            return


def fixture(api, key, field, code):
    body, _ = api.request(f"match {field.upper()}", f"/v1/match?{field}={code}", key, (200,))
    items = body.get("items")
    require(isinstance(items, list), "match response missing candidates")
    for item in map(obj, items):
        album = obj(item.get("album"))
        if item.get(field) != code:
            continue
        require(all(isinstance(value, str) and CATALOG_ID.fullmatch(value)
                    for value in (item.get("track_id"), album.get("id")))
                and isinstance(album.get("title"), str) and album["title"]
                and all(type(item.get(field)) is int and item[field] > 0
                        for field in ("disc_number", "track_number", "duration"))
                and isinstance(item.get("upc"), str) and re.fullmatch(r"[0-9]{13}", item["upc"])
                and isinstance(item.get("quality"), dict), "match candidate is missing job metadata")
        return item
    raise ContractError("match response did not contain the expected identifier")


def start(api, key, payload, *, send_headers=None):
    job, _ = api.request(f"create {payload['type']} job", "/v1/jobs", key, (202,),
                         payload=payload, send_headers=send_headers)
    require(isinstance(job.get("id"), str) and JOB_ID.fullmatch(job["id"])
            and job.get("type") == payload["type"] and job.get("catalog_id") == payload["id"],
            "job creation returned the wrong identity")
    return job["id"]


def check_progress(track, rid):
    """Every polled track carries a stage and byte counters that fit its status."""
    track = obj(track)
    status = track.get("status")
    stage, done, total = (track.get(name, "missing") for name in ("stage", "bytes_done", "bytes_total"))
    count = lambda value: type(value) is int and value >= 0
    if status == "queued":
        fits = stage == "queued" and done is None and total is None
    elif status == "running":
        fits = (stage in ("downloading", "tagging", "copying") and count(done)
                and (total is None or (count(total) and done <= total))
                and (stage == "downloading" or (total is not None and done == total)))
    elif status == "done":
        fits = stage == "done" and count(done) and done == total == track.get("bytes")
    else:
        fits = stage is None and done is None and total is None
    require(fits, f"track progress does not fit its status rid={rid}")


def poll(api, key, job_id, *, callback=False, callback_attempts=None):
    deadline = time.monotonic() + 600
    rid = "missing"
    while time.monotonic() < deadline:
        job, rid = api.request("poll job", f"/v1/jobs/{job_id}", key, (200,), quiet=True)
        require(job.get("id") == job_id, f"poll returned the wrong job ID rid={rid}")
        state = job.get("status")
        delivery = obj(job.get("callback"))
        ahead = obj(job.get("queue")).get("tracks_ahead")
        require(type(ahead) is int and ahead >= 0, f"job status has no queue position rid={rid}")
        for track in job.get("tracks") or []:
            check_progress(track, rid)
        if state not in ("queued", "running", "done"):
            raise ContractError(f"job failed rid={rid}")
        if delivery.get("status") == "failed":
            status = delivery.get("last_status")
            status = status if type(status) is int and 100 <= status <= 599 else "unavailable"
            raise ContractError(f"callback failed receiver_status={status} rid={rid}")
        if state == "done" and (not callback or delivery.get("status") == "delivered"):
            print(f"poll completed job={job_id} HTTP 200 rid={rid}", flush=True)
            progress = obj(job.get("progress"))
            tracks = job.get("tracks")
            require(ahead == 0, "finished job still reports tracks ahead")
            require(isinstance(tracks, list) and tracks
                    and progress.get("tracks_total") == progress.get("tracks_done") == len(tracks)
                    and progress.get("tracks_failed") == 0
                    and all(obj(track).get("status") == "done" for track in tracks),
                    "job did not finish all tracks")
            if callback:
                require(delivery.get("last_status") == 204 and (
                    callback_attempts is None or delivery.get("attempts") == callback_attempts
                ), "callback delivery did not match the expected status and attempt count")
            return job
        time.sleep(POLL_SECONDS)
    raise ContractError(f"job completion timed out job={job_id} rid={rid}")


def link_signature(key, job_id, name, expires):
    message = f"job-file-link-v1\n{job_id}\n{name}\n{expires}".encode()
    return hmac.digest(key.encode(), message, "sha256").hex()


def signed_file(api, key, owner, job):
    job_id = job["id"]
    track = job["tracks"][0]
    name = track.get("file", "")
    require(isinstance(name, str) and FLAC_NAME.fullmatch(name) and track.get("format_id") == 6,
            "job did not record a CD-quality FLAC")
    body, _ = api.request(f"list {job['type']} files", f"/v1/jobs/{job_id}/files", key, (200,))
    files = body.get("files")
    expires = body.get("expires_at")
    require(body.get("job") == job_id and body.get("status") == "done"
            and type(expires) is int and 840 <= expires - int(time.time()) <= 960
            and isinstance(files, list) and all(isinstance(item, dict) for item in files),
            "file listing returned the wrong job, files, or expiry")
    by_name = {item.get("name"): item for item in files if isinstance(item.get("name"), str)}
    require(all(obj(ready).get("file") in by_name for ready in job["tracks"]),
            "file listing is missing a completed track")
    item = by_name[name]
    require(item.get("content_type") == "audio/flac" and item.get("bytes") == track.get("bytes")
            and type(item.get("bytes")) is int and item["bytes"] > 0 and isinstance(item.get("url"), str),
            "file listing did not describe the completed FLAC")
    path = f"/v1/jobs/{job_id}/files/{name}"
    # Reject unexpected origins, paths, or credentials in the URL, without logging its value.
    try:
        link = urlsplit(item["url"])
        query = parse_qs(link.query, strict_parsing=True, max_num_fields=2)
    except ValueError:
        raise ContractError("file listing returned a malformed signed link") from None
    signature = link_signature(key, job_id, name, expires)
    require((link.scheme, link.netloc, link.path, link.fragment) == ("https", api.host, path, "")
            and query == {"expires": [str(expires)], "signature": [signature]},
            "file link was not signed for the creating service key and site")
    live_path = f"{path}?{urlencode({'expires': expires, 'signature': signature})}"
    tags, _ = api.request(f"fetch {job['type']} FLAC", live_path, key, (200,), read=flac_comments)
    require(track.get("isrc") in tags.get("ISRC", set()) and job.get("upc") in tags.get("UPC", set()),
            "FLAC tags did not contain the job's ISRC and UPC")
    api.request("unsatisfiable stored file range", live_path, key, (416,), error="range_not_satisfiable",
                send_headers={"Range": f"bytes={item['bytes']}-"},
                expect_headers={"Content-Range": f"bytes */{item['bytes']}", "Accept-Ranges": "bytes"})
    api.request("another download key", live_path, owner, (403,), error="link_invalid_or_expired")
    api.request("anonymous file link", live_path, None, (403,), error="forbidden")
    # Sign the past timestamp with the same MAC as a genuine link to isolate expiry from tampering.
    expired = int(time.time()) - 60
    query = urlencode({"expires": expired, "signature": link_signature(key, job_id, name, expired)})
    api.request("expired signed link", f"{path}?{query}", key, (403,), error="link_invalid_or_expired")


def cancel_album(api, owner, key, album_request):
    job_id = start(api, key, album_request)
    path = f"/v1/jobs/{job_id}"
    api.request("another download key cannot cancel", path, owner, (404,),
                method="DELETE", error="not_found")
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        state, _ = api.request("wait for a partial album", f"{path}/files", key, (200,), quiet=True)
        require(state.get("status") in ("queued", "running"), "album finished before cancellation")
        file = next((item for item in state.get("files", [])
                     if item.get("content_type") == "audio/flac"), None)
        if file:
            break
        time.sleep(2)
    else:
        raise ContractError("album had no FLAC to remove before cancellation")
    file = urlsplit(file["url"])
    require(file.scheme == "https" and file.netloc == api.host
            and file.path.startswith(f"{path}/files/"), "invalid partial file link")

    cancelled, _ = api.request("cancel running album", path, key, (200,), method="DELETE")
    require(cancelled.get("status") == "cancelled" and type(cancelled.get("finished_at_ms")) is int,
            "cancellation did not return a terminal job")
    repeated, _ = api.request("repeat cancellation", path, key, (200,), method="DELETE")
    require(repeated.get("status") == "cancelled" and
            repeated.get("finished_at_ms") == cancelled["finished_at_ms"],
            "repeat cancellation changed the terminal state")
    api.request("cancelled file link", f"{file.path}?{file.query}", key, (404,), error="not_found")
    files, _ = api.request("files after cancellation", f"{path}/files", key, (200,))
    require(files.get("status") == "cancelled" and files.get("files") == [],
            "cancelled job still advertises files")
    return job_id


def verify_partial_album_and_retry(api, owner, key, album_request, full, cancelled_id,
                                   rehearsal, receipt_key):
    selected = full["tracks"][-1]
    request = {**album_request, "track_ids": [selected["track_id"]]}
    api.request("foreign album track", "/v1/jobs", key, (422,),
                payload={**request, "track_ids": [selected["track_id"], "18446744073709551615"]},
                error="track_not_in_album")
    api.request("empty album track selection", "/v1/jobs", key, (400,),
                payload={**request, "track_ids": []}, error="invalid_track_ids")
    partial = poll(api, key, start(api, key, request))
    require(len(partial["tracks"]) == 1 and
            all(partial["tracks"][0][field] == selected[field]
                for field in ("track_id", "disc_number", "track_number")),
            "partial job did not preserve the selected track")
    require(start(api, key, request) == partial["id"], "stored album selection was admitted twice")
    require(start(api, key, album_request) == full["id"], "full album was replaced by a subset")
    saved = full["progress"]["bytes"] - partial["progress"]["bytes"]
    require(saved > 0, "partial album did not save stored job bytes")
    signed_file(api, key, owner, partial)
    print(f"partial album R2 job bytes full={full['progress']['bytes']} "
          f"partial={partial['progress']['bytes']} saved={saved}", flush=True)

    api.request("retry fully completed job", f"/v1/jobs/{partial['id']}/retry", key, (409,),
                method="POST", error="job_not_retryable")
    path = f"/v1/jobs/{cancelled_id}"
    closed, _ = api.request("read cancelled tracks", path, key, (200,))
    api.request("anonymous retry", f"{path}/retry", None, (403,),
                method="POST", error="forbidden")
    api.request("another download key cannot retry", f"{path}/retry", owner, (404,),
                method="POST", error="not_found")
    accepted, _ = api.request("retry cancelled tracks", f"{path}/retry", key, (202,), method="POST")
    require(accepted["id"] == cancelled_id and accepted["finished_at_ms"] is None
            and all(item["status"] == "queued" for item in accepted["tracks"] + accepted["assets"]),
            "retry did not reopen all work on the same job")
    retried = poll(api, key, cancelled_id, callback=True)
    verify_rehearsal_receipt(rehearsal, receipt_key, retried)
    files, _ = api.request("list retried files", f"{path}/files", key, (200,))
    by_name = {file["name"]: file for file in files["files"]}
    for before, after in zip(closed["tracks"], retried["tracks"], strict=True):
        require(before["track_id"] == after["track_id"], "retry changed track order")
        listed = by_name.get(after["file"], {})
        require(listed.get("content_type") == "audio/flac" and listed.get("bytes") == after["bytes"],
                "retry did not restore a signed FLAC for each track")
    for asset in full["assets"]:
        if asset["status"] == "done":
            require(asset["file"] in by_name, "retry did not restore an album asset")
    require(set(by_name) == {item["file"] for item in retried["tracks"] + retried["assets"]
                             if item["status"] == "done"}
            and len(files["files"]) == retried["progress"]["files"]
            and sum(file["bytes"] for file in files["files"]) == retried["progress"]["bytes"],
            "file listing differs from completed retry progress")


def verify_cancellation(api, key, receiver, receipt_key, job_id):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        job, _ = api.request("poll cancelled job", f"/v1/jobs/{job_id}", key, (200,), quiet=True)
        objects, _ = receiver.request("check cancelled R2 prefix", f"/job-objects/{job_id}",
                                      receipt_key, (200,), quiet=True)
        delivery = obj(job.get("callback"))
        require(job.get("status") == "cancelled", "cancelled job changed status")
        require(job.get("failure_reason") == "job_cancelled", "cancelled job is missing its reason")
        if delivery.get("status") == "delivered" and objects.get("empty") is True:
            require(delivery.get("attempts") == 1, "cancellation scheduled another callback")
            require(delivery.get("last_status") == 204, "receiver did not acknowledge cancellation")
            return job
        time.sleep(POLL_SECONDS)
    raise ContractError("cancelled job callback or R2 cleanup did not finish")


def verify_job_list(api, owner, key, album, cancelled_id, track):
    expected_fields = {"id", "type", "catalog_id", "quality", "priority", "status", "tracks_done",
                       "tracks_failed", "tracks_total", "created_at", "updated_at"}
    items = []
    cursor = None
    for expected in (track["id"], album["id"], cancelled_id):
        query = urlencode({"limit": 1, **({"cursor": cursor} if cursor else {})})
        page, _ = api.request("page through service jobs", f"/v1/jobs?{query}", key, (200,),
                              expect_headers={"Cache-Control": "private, no-store"})
        require(page.keys() == {"items", "next_cursor"} and isinstance(page["items"], list)
                and len(page["items"]) == 1, "job listing returned the wrong page shape")
        item = obj(page["items"][0])
        require(item.keys() == expected_fields and item["id"] == expected,
                "job listing returned unexpected fields or the wrong job order")
        try:
            created = datetime.fromisoformat(item["created_at"])
            updated = datetime.fromisoformat(item["updated_at"])
        except (TypeError, ValueError):
            raise ContractError("job listing returned an invalid timestamp") from None
        require(created.tzinfo is not None and updated.tzinfo is not None
                and updated >= created and item["quality"] == 6,
                "job listing returned invalid timestamps or quality")
        items.append(item)
        cursor = page["next_cursor"]
        if expected != cancelled_id:
            require(isinstance(cursor, str) and cursor, "job listing omitted the next cursor")
        else:
            require(cursor is None, "final job page has a cursor")

    done_track, done_album, cancelled = items
    for item, detail in ((done_track, track), (done_album, album)):
        require(item["type"] == detail["type"] and item["catalog_id"] == detail["catalog_id"]
                and item["status"] == "done" and item["tracks_failed"] == 0
                and item["tracks_done"] == item["tracks_total"] == len(detail["tracks"]),
                "job listing differs from the completed job")
    query = urlencode({"status": "done", "since": done_track["created_at"]})
    done, _ = api.request("filter jobs by status and since", f"/v1/jobs?{query}", key, (200,))
    require(done == {"items": [done_track], "next_cursor": None}, "job listing ignored status or since")
    page, _ = api.request("list cancelled jobs", "/v1/jobs?status=cancelled", key, (200,))
    require(cancelled["status"] == "cancelled" and page == {"items": [cancelled], "next_cursor": None},
            "job listing omitted the cancelled job")
    page, _ = api.request("list partially completed jobs", "/v1/jobs?status=partial", key, (200,))
    require(page == {"items": [], "next_cursor": None}, "partial filter returned a done or cancelled job")
    owner_page, _ = api.request("owner cannot list service jobs", "/v1/jobs", owner, (200,))
    require(owner_page == {"items": [], "next_cursor": None}, "another key's jobs appeared in the list")


def read_live(api, key, job_id, *, byte_range=None, limit=1024):
    """Read the start of GET /v1/jobs/{id}/live. Returns the response, its first bytes and the
    seconds until the first body byte. A response with no body byte is not a success."""
    headers = {"Authorization": f"Bearer {key}", "User-Agent": "catalog-job-contract/1.0"}
    if byte_range:
        headers["Range"] = f"bytes={byte_range}"
    try:
        with closing(HTTPSConnection(api.host, timeout=45)) as connection:
            started = time.monotonic()
            connection.request("GET", f"/v1/jobs/{job_id}/live", headers=headers)
            response = connection.getresponse()
            rid = response.getheader("X-Request-Id") or "missing"
            require(RID.fullmatch(rid), "live read returned no request ID")
            status = response.status
            if status >= 400:
                return response, status, read_json(response), None, rid
            first = response.read(1)
            waited = time.monotonic() - started
            return response, status, first + response.read(limit - 1), waited, rid
    except (OSError, HTTPException, ValueError):
        raise ContractError("live read failed") from None


def live_total(response, status, byte_range_start=0):
    """The total size a live response promises, from Content-Range or Content-Length."""
    if status == 206:
        match = re.fullmatch(r"bytes (\d+)-(\d+)/(\d+)", response.getheader("Content-Range") or "")
        require(match and int(match[1]) == byte_range_start and int(match[2]) < int(match[3]),
                "live range response carried no usable Content-Range")
        return int(match[3])
    require(status == 200 and byte_range_start == 0, "live read returned an unexpected status")
    return int(response.getheader("Content-Length") or 0)


def verify_live_job(api, owner, key, rehearsal, receipt_key, album):
    """A live job streams its track while the one transfer runs, with a stable total size."""
    listing, _ = api.request("album tracks for the live job", f"/v1/albums/{album['album']['id']}",
                             key, (200,))
    items = [item for item in obj(listing.get("tracks")).get("items", []) if isinstance(item, dict)
             and isinstance(item.get("id"), str) and type(item.get("duration")) is int]
    require(items, "album listing had no tracks for the live job")
    track = min(items, key=lambda item: item["duration"])
    request = {"type": "track", "id": track["id"], "quality": 5, "priority": "live",
               "callback_url": f"{rehearsal.base}/callback"}
    api.request("live job on a non-track", "/v1/jobs", key, (422,), error="live_track_only",
                payload={**request, "type": "album", "id": album["album"]["id"]})
    api.request("unknown priority", "/v1/jobs", key, (400,), error="invalid_priority",
                payload={**request, "priority": "urgent"})
    job_id = start(api, key, request)
    require(start(api, key, request) == job_id, "a repeated live request started a second job")
    api.request("another key cannot stream a live job", f"/v1/jobs/{job_id}/live", owner, (404,),
                error="not_found")
    api.request("anonymous live read", f"/v1/jobs/{job_id}/live", None, (403,), error="forbidden")
    for attempt in range(3):
        response, status, first, waited, rid = read_live(api, key, job_id, byte_range="0-", limit=65536)
        if status != 503:
            break
        require(response.getheader("Retry-After") == "1" and attempt < 2, "live read never started")
    print(f"live first byte HTTP {status} after {waited:.2f}s rid={rid}", flush=True)
    require(status == 206 and waited is not None, "live read did not return a partial response")
    total = live_total(response, status)
    require(total > 0 and response.getheader("Accept-Ranges") == "bytes"
            and response.getheader("Content-Type") == "audio/mpeg"
            and int(response.getheader("Content-Length") or 0) == total
            and len(first) == 65536, "live response headers or body were wrong")
    # A seek inside the pieces that already exist, and one past the end.
    seek = min(total - 4096, 2 * 1024 * 1024)
    response, status, middle, _, rid = read_live(api, key, job_id, byte_range=f"{seek}-", limit=4096)
    print(f"live seek HTTP {status} rid={rid}", flush=True)
    require(status == 206 and live_total(response, status, seek) == total and len(middle) == 4096,
            "live seek changed the total size")
    api.request("live range past the end", f"/v1/jobs/{job_id}/live", key, (416,),
                error="range_not_satisfiable", send_headers={"Range": f"bytes={total}-"})
    job = poll(api, key, job_id, callback=True)
    verify_rehearsal_receipt(rehearsal, receipt_key, job)
    done = obj(job["tracks"][0])
    require(job.get("priority") == "live" and done.get("attempts") == 1 and done.get("retry_count") == 0,
            "the live track was transferred more than once")
    response, status, again, _, rid = read_live(api, key, job_id, byte_range="0-", limit=65536)
    print(f"live read after completion HTTP {status} rid={rid}", flush=True)
    require(status == 206 and live_total(response, status) == total and again == first,
            "a finished live job changed its total size or bytes")


def verify_rehearsal_receipt(receiver, receipt_key, job):
    path = f"/receipts/{job['id']}"
    deadline = time.monotonic() + 120
    while True:
        result, rid = receiver.request("rehearsal callback receipt", path, receipt_key, (200,), quiet=True)
        receipts = result.get("receipts")
        require(isinstance(receipts, list), "rehearsal receipt response is missing its receipt list")
        for item in map(obj, receipts):
            callback = obj(item.get("callback"))
            summary = obj(callback.get("job"))
            if (item.get("signature_verified") is True and callback.get("event") == "job.finished"
                    and type(callback.get("sent_at")) is int
                    and all(summary.get(field) == job[field]
                            for field in ("id", "type", "status", "catalog_id", "progress"))):
                print(f"Rehearsal receipt {receiver.base}{path} signature_verified=true "
                      f"job_status={job['status']} rid={rid}", flush=True)
                return
        require(time.monotonic() < deadline, "verified rehearsal receipt did not propagate")
        time.sleep(5)


def run(api, owner, key, receiver, receipt_key, revoke, rehearsal):
    page, _ = api.request("new service key has no jobs", "/v1/jobs", key, (200,))
    require(page == {"items": [], "next_cursor": None}, "new service key has a nonempty job list")
    track = fixture(api, key, "isrc", ISRC)
    album = fixture(api, key, "upc", UPC)
    track_request = {"type": "track", "id": track["track_id"], "quality": 6,
                     "callback_url": f"{receiver.base}/callback"}
    album_request = {"type": "album", "id": album["album"]["id"], "quality": 6,
                     "callback_url": f"{rehearsal.base}/callback"}
    cancelled_id = cancel_album(api, owner, key, album_request)
    # The replacement is admitted before waiting for R2 cleanup or the callback.
    replay = {"Idempotency-Key": "contract-album"}
    album_id = start(api, key, album_request, send_headers=replay)
    require(album_id != cancelled_id, "a cancelled job prevented replacement")
    require(start(api, key, album_request, send_headers=replay) == album_id,
            "idempotency retry returned a different job")
    require(start(api, key, album_request) == album_id, "equivalent active job was admitted twice")
    api.request("same idempotency key with a different body", "/v1/jobs", key, (409,),
                payload=track_request, send_headers=replay, error="idempotency_conflict")
    api.request("invalid job idempotency key", "/v1/jobs", key, (400,), payload=album_request,
                send_headers={"Idempotency-Key": "invalid,key"}, error="invalid_job_idempotency_key")
    api.request("second job while album runs", "/v1/jobs", key, (429,), payload=track_request,
                error="jobs_in_flight_limit")
    cancelled = verify_cancellation(api, key, receiver, receipt_key, cancelled_id)
    verify_rehearsal_receipt(rehearsal, receipt_key, cancelled)
    album_job = poll(api, key, album_id, callback=True)
    require(len(album_job["tracks"]) > 1 and str(album_job.get("upc")).zfill(13) == UPC,
            "album job did not contain the matched release")
    verify_rehearsal_receipt(rehearsal, receipt_key, album_job)
    signed_file(api, key, owner, album_job)
    require(start(api, key, album_request) == album_id, "stored album was admitted twice")

    api.request("completed job cannot be cancelled", f"/v1/jobs/{album_id}", key, (409,),
                method="DELETE", error="job_not_cancellable")
    track_id = start(api, key, track_request)
    track_job = poll(api, key, track_id, callback=True, callback_attempts=2)
    require(len(track_job["tracks"]) == 1 and obj(track_job["tracks"][0]).get("isrc") == ISRC,
            "track job did not contain the matched recording")
    verify_job_list(api, owner, key, album_job, cancelled_id, track_job)
    signed_file(api, key, owner, track_job)
    sent_at = []
    for attempt, status in ((1, 503), (2, 204)):
        receipt, _ = receiver.request(f"callback receipt #{attempt}", f"/receipts/{track_id}/{attempt}",
                                      receipt_key, (200,))
        require(receipt.get("job") == track_id and receipt.get("attempt") == attempt
                and receipt.get("status") == status and type(receipt.get("sent_at")) is int,
                "receiver did not attest to the expected signed delivery")
        sent_at.append(receipt["sent_at"])
        print(f"callback attempt={attempt} verified_hmac=true receiver_status={status}", flush=True)
    require(sent_at[1] > sent_at[0], "callback was not retried after the first delivery")

    redeliver_path = f"/v1/jobs/{track_id}/callback/redeliver"
    api.request("another download key cannot redeliver", redeliver_path, owner, (403,),
                payload={}, error="forbidden")
    api.request("delivered callback cannot be redelivered", redeliver_path, key, (409,),
                payload={}, error="callback_not_redeliverable")

    verify_partial_album_and_retry(api, owner, key, album_request, album_job, cancelled_id,
                                   rehearsal, receipt_key)
    verify_live_job(api, owner, key, rehearsal, receipt_key, album)
    revoke()
    path = f"/v1/match?isrc={ISRC}"
    wait_for_status(api, "revoked service key", path, key, 401, error="unauthorized")
    api.request("owner key after revocation", path, owner, (200,))
