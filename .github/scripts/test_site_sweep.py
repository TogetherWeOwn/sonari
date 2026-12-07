#!/usr/bin/env python3
"""Delete finished parallel test sites on Cloudflare. No AI, stdlib only.

Owner rule 2026-12-04 (via MausBot): test sites live on *.workers.dev only and
are cleaned up automatically. Canonical copy:
/home/ubuntu/t3-handoff/tools/test-site-sweep/test_site_sweep.py

Owner tag = name prefix. Every test-site resource is named
    ts-<project>-<key>[-<role>]
where <key> is `pr<N>` for a pull request or a row slug of lower-case
letters and digits only (no hyphens: the first hyphen after the key starts
the role). The Worker
and its D1 databases, R2 buckets, queues, KV namespaces and Hyperdrive configs
share the `ts-<project>-<key>` prefix, so deleting a key deletes all of it
(Worker secrets go with the Worker).

A key is deleted when ANY of:
  * its keyed PR is merged, closed, or missing;
  * nothing under it changed for --idle-hours (default 24);
  * it is older than --max-hours (default 24), counted from first creation;
    a longer-lived site is deleted and recreated, never kept.
A test site with a custom domain or route fails preflight before any writes.

Env: CLOUDFLARE_API_TOKEN, CLOUDFLARE_ACCOUNT_ID, GITHUB_TOKEN (PR lookups),
GITHUB_REPOSITORY. Without --apply the sweep only reads inventory.
"""
import argparse, datetime as dt, json, os, re, sys, time, urllib.error, urllib.parse, urllib.request, uuid
from pathlib import Path
import tomllib

CF = "https://api.cloudflare.com/client/v4"
PROPAGATION_DELAYS = (2, 4, 8, 16, 30, 30)
WRANGLER_CONFIG = Path(__file__).resolve().parents[2] / "workers/api/wrangler.toml"

def http(method, url, token, body=None, ctype="application/json"):
    data = None if body is None else (body if isinstance(body, bytes) else json.dumps(body).encode())
    req = urllib.request.Request(url, data=data, method=method)
    req.add_header("Authorization", f"Bearer {token}")
    if data is not None:
        req.add_header("Content-Type", ctype)
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            raw = r.read()
            try:
                return r.status, (json.loads(raw) if raw else {})
            except ValueError:
                return r.status, {"raw": raw[:300].decode(errors="replace")}
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw)
        except Exception:
            return e.code, {"raw": raw[:300].decode(errors="replace")}

def ts(s):
    if not s:
        return None
    s = s.replace("Z", "+00:00")
    s = re.sub(r"\.(\d{6})\d+", r".\1", s)
    d = dt.datetime.fromisoformat(s)
    return d if d.tzinfo else d.replace(tzinfo=dt.timezone.utc)

class Cloudflare:
    def __init__(self, token, account, http=http):
        self.t, self.a, self.http = token, account, http
    def get_all(self, path, key=None):
        out, page, cursor, seen = [], 1, None, set()
        while True:
            sep = "&" if "?" in path else "?"
            q = f"cursor={urllib.parse.quote(cursor)}" if cursor else f"page={page}"
            code, body = self.http("GET", f"{CF}/accounts/{self.a}/{path}{sep}{q}&per_page=100", self.t)
            if path.startswith("workers/scripts/") and (code == 404 or script_missing(body)):
                return []
            if code != 200 or body.get("success") is False:
                raise RuntimeError(f"GET {path} failed ({code})")
            res = body.get("result")
            result_cursor = None
            if isinstance(res, dict):  # R2 buckets
                result_cursor = res.get("cursor")
                res = res.get(key or "buckets")
            if not isinstance(res, list):
                raise RuntimeError(f"Invalid list response for {path}")
            info = body.get("result_info") or {}
            next_cursor = info.get("cursor") or result_cursor
            if path.endswith("/objects"):
                truncated = info.get("is_truncated")
                if truncated is False:
                    next_cursor = None
                elif truncated is True and not next_cursor:
                    raise RuntimeError(f"Missing continuation cursor for {path}")
            first = json.dumps(res[0], sort_keys=True) if res else None
            if not res or first in seen:  # empty, or an endpoint that ignores paging
                if next_cursor or (cursor and res) or (info.get("total_count") or 0) > len(out):
                    raise RuntimeError(f"Incomplete list response for {path}")
                return out
            seen.add(first)
            out += res
            cursor = next_cursor
            if cursor:
                continue
            if path == "r2/buckets" or path.endswith("/objects"):
                return out
            if info.get("total_pages") is not None:
                if page >= info["total_pages"]:
                    return out
                page += 1
                continue
            if len(res) < 100 or (info.get("total_count") is not None and len(out) >= info["total_count"]):
                return out
            page += 1
    def kv_seen(self, ns_id, now, *, mark=False):
        """KV namespaces carry no timestamps: keep a first-seen marker inside the
        namespace itself, so age and idle rules apply to it with no outside state."""
        url = f"{CF}/accounts/{self.a}/storage/kv/namespaces/{ns_id}/values/__ts_sweep_seen"
        code, body = self.http("GET", url, self.t)
        if code == 200:
            try:
                return ts(body["seen"])
            except Exception:
                pass  # unreadable marker: rewrite it below
        elif code != 404:
            return None  # cannot read: age unknown, keep it this run
        if mark:
            c, _ = self.http("PUT", url, self.t, json.dumps({"seen": now.strftime("%Y-%m-%dT%H:%M:%SZ")}).encode(), "text/plain")
            if c != 200:
                raise RuntimeError(f"Could not record first-seen time for test KV ({c})")
            return now
        return None
    def delete(self, path):
        code, body = self.http("DELETE", f"{CF}/accounts/{self.a}/{path}", self.t)
        if path.startswith("workers/scripts/") and script_missing(body):
            return True, code, body
        return code == 404 or (code in (200, 204) and body.get("success") is not False), code, body

    def read(self, path):
        code, body = self.http("GET", f"{CF}/accounts/{self.a}/{path}", self.t)
        if code == 404 or (path.startswith("workers/scripts/") and script_missing(body)):
            return None
        if code != 200 or body.get("success") is False or not isinstance(body.get("result"), dict):
            raise RuntimeError(f"GET {path} failed ({code})")
        return body["result"]

    def patch_bindings(self, path, bindings):
        boundary = uuid.uuid4().hex
        settings = json.dumps({"bindings": bindings})
        body = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"settings\"\r\n"
                f"Content-Type: application/json\r\n\r\n{settings}\r\n--{boundary}--\r\n").encode()
        code, response = self.http("PATCH", f"{CF}/accounts/{self.a}/{path}", self.t, body,
                                   f"multipart/form-data; boundary={boundary}")
        if code == 404 or script_missing(response):
            return
        if code != 200 or response.get("success") is not True:
            raise RuntimeError(f"PATCH {path} failed ({code})")

def script_missing(body):
    return any(error.get("code") == 10007 for error in body.get("errors") or [])

def inventory(cf, prefix, now=None, *, read_kv=True, include_databases=True):
    """All ts- resources: list of dicts kind/name/id/time."""
    items = []
    for w in cf.get_all("workers/scripts"):
        if w["id"].startswith(prefix):
            items.append({"kind": "worker", "name": w["id"], "id": w["id"],
                          "created": ts(w.get("created_on")), "modified": ts(w.get("modified_on"))})
    for d in cf.get_all("d1/database") if include_databases else ():
        if d["name"].startswith(prefix):
            items.append({"kind": "d1", "name": d["name"], "id": d["uuid"], "created": ts(d.get("created_at")), "modified": None})
    for b in cf.get_all("r2/buckets"):
        if b["name"].startswith(prefix):
            items.append({"kind": "r2", "name": b["name"], "id": b["name"], "created": ts(b.get("creation_date")), "modified": None})
    for q in cf.get_all("queues"):
        if q["queue_name"].startswith(prefix):
            items.append({"kind": "queue", "name": q["queue_name"], "id": q["queue_id"],
                          "created": ts(q.get("created_on")), "modified": ts(q.get("modified_on"))})
    for k in cf.get_all("storage/kv/namespaces"):
        if k["title"].startswith(prefix):
            seen = cf.kv_seen(k["id"], now) if read_kv else None
            items.append({"kind": "kv", "name": k["title"], "id": k["id"], "created": seen, "modified": None})
    for h in cf.get_all("hyperdrive/configs") if include_databases else ():
        if h["name"].startswith(prefix):
            items.append({"kind": "hyperdrive", "name": h["name"], "id": h["id"],
                          "created": ts(h.get("created_on")), "modified": ts(h.get("modified_on"))})
    return items

def site_key(name, prefix):
    return prefix + name[len(prefix):].split("-")[0]

def validate_key(key):
    if not re.fullmatch(r"[a-z0-9]{1,40}", key):
        raise SystemExit("Test-site key must contain 1-40 lower-case letters or digits")

def pr_state(repo, number, token, http=http):
    pulls = f"https://api.github.com/repos/{repo}/pulls"
    code, body = http("GET", f"{pulls}/{number}", token)
    if code == 404:
        # GitHub also returns 404 for inaccessible private repositories.
        access, result = http("GET", f"{pulls}?per_page=1", token)
        if access == 200 and isinstance(result, list):
            return "missing"
    if code != 200 or body.get("state") not in ("open", "closed"):
        raise RuntimeError(f"Could not verify PR #{number} ({code})")
    return "merged" if body.get("merged_at") else body.get("state")

def decide(groups, now, idle_h, max_h, pr_lookup):
    """groups: key -> items. Returns key -> reason for keys to delete."""
    out = {}
    for key, items in groups.items():
        times_c = [i["created"] for i in items if i["created"]]
        times_m = [i["modified"] or i["created"] for i in items if (i["modified"] or i["created"])]
        m = re.search(r"-pr(\d+)$", key)  # key has no hyphen after the prefix
        state = pr_lookup(int(m.group(1))) if m else None
        if state in ("merged", "closed", "missing"):
            out[key] = f"PR {state}"
        elif times_c and now - min(times_c) > dt.timedelta(hours=max_h):
            out[key] = f"older than {max_h} h"
        elif times_m and now - max(times_m) > dt.timedelta(hours=idle_h):
            out[key] = f"idle over {idle_h} h"
    return out

ORDER = {"worker": 0, "queue": 1, "hyperdrive": 2, "kv": 3, "d1": 4, "r2": 5}

def queue_attachments(cf, item):
    queue = cf.read(f"queues/{item['id']}")
    if queue is None:
        return [], []
    if queue.get("queue_name") != item["name"] or queue.get("queue_id") != item["id"]:
        raise RuntimeError(f"Queue identity changed for {item['name']}")
    attachments = []
    for kind in ("consumers", "producers"):
        entries = queue.get(kind, [])
        if (not isinstance(entries, list) or not all(isinstance(entry, dict) for entry in entries)
                or queue.get(f"{kind}_total_count", len(entries)) != len(entries)):
            raise RuntimeError(f"Incomplete queue {kind} for {item['name']}")
        attachments.append(entries)
    return attachments

def detach_queues(cf, items):
    workers = {item["name"] for item in items if item["kind"] == "worker"}
    queues = [item for item in items if item["kind"] == "queue"]
    consumers, producers = [], {}
    for queue in queues:
        readers, writers = queue_attachments(cf, queue)
        for reader in readers:
            consumer_id = reader.get("consumer_id")
            worker = reader.get("script_name") or reader.get("script")
            if not worker and reader.get("environment") in (None, "production"):
                worker = reader.get("service")
            if (reader.get("type") != "worker" or worker not in workers
                    or not isinstance(consumer_id, str) or not re.fullmatch(r"[a-zA-Z0-9_-]+", consumer_id)):
                raise RuntimeError(f"Unverified consumer on {queue['name']}")
            consumers.append((queue, consumer_id))
        for writer in writers:
            worker = writer.get("script")
            if writer.get("type") != "worker" or worker not in workers:
                raise RuntimeError(f"Unverified producer on {queue['name']}")
            producers.setdefault(worker, set()).add(queue["name"])

    for queue, consumer_id in consumers:
        ok, code, _ = cf.delete(f"queues/{queue['id']}/consumers/{consumer_id}")
        if not ok:
            raise RuntimeError(f"Consumer detach failed on {queue['name']} ({code})")
        print(f"  detached consumer from {queue['name']} ({code})")

    for worker, queue_names in producers.items():
        path = f"workers/scripts/{worker}/settings"
        settings = cf.read(path)
        if settings is None:
            continue
        bindings = settings.get("bindings")
        if not isinstance(bindings, list) or not all(
            isinstance(binding, dict) and isinstance(binding.get("name"), str)
            and isinstance(binding.get("type"), str) for binding in bindings
        ):
            raise RuntimeError(f"Invalid bindings for {worker}")
        # Inherit retained bindings by name, including secrets, without sending their values.
        retained = [{"name": binding["name"], "type": "inherit"} for binding in bindings
                    if not (binding["type"] == "queue" and binding.get("queue_name") in queue_names)]
        if len(retained) != len(bindings):
            cf.patch_bindings(path, retained)
            print(f"  detached queue producer bindings from {worker}")

    for queue in queues:
        if any(queue_attachments(cf, queue)):
            raise RuntimeError(f"Queue attachments remain on {queue['name']}")

def remove(cf, item):
    k = item["kind"]
    if k == "worker":
        return cf.delete(f"workers/scripts/{item['id']}?force=true")
    if k == "d1":
        return cf.delete(f"d1/database/{item['id']}")
    if k == "queue":
        return cf.delete(f"queues/{item['id']}")
    if k == "kv":
        return cf.delete(f"storage/kv/namespaces/{item['id']}")
    if k == "hyperdrive":
        return cf.delete(f"hyperdrive/configs/{item['id']}")
    if k == "r2":
        path = f"r2/buckets/{item['id']}"
        ok, code, body = cf.delete(path)
        # R2 reports a bucket as non-empty (409) until object deletes propagate,
        # so empty it again and retry with backoff.
        for delay in (0, *PROPAGATION_DELAYS):
            if code != 409:
                break
            time.sleep(delay)
            empty_bucket(cf, path, item["name"])
            ok, code, body = cf.delete(path)
        return ok, code, body
    raise ValueError(k)

def empty_bucket(cf, path, name):
    objects = cf.get_all(f"{path}/objects", key="objects")
    for entry in objects:
        object_key = entry.get("key")
        if not isinstance(object_key, str) or object_key in ("", ".", ".."):
            raise RuntimeError(f"Invalid object key in {name}")
        ok, code, _ = cf.delete(f"{path}/objects/{urllib.parse.quote(object_key, safe='')}")
        if not ok:
            raise RuntimeError(f"Object deletion failed in {name} ({code})")
    print(f"  emptied {name}: {len(objects)} objects")

def check_scope(cf, prefix, items):
    with WRANGLER_CONFIG.open("rb") as source:
        config = tomllib.load(source)
    if prefix != config["env"]["test-site"]["name"] + "-":
        raise RuntimeError("Sweep prefix does not match the configured test-site deployment")

    kinds = {"kv_namespace": ("kv", "namespace_id"), "r2_bucket": ("r2", "bucket_name"),
             "queue": ("queue", "queue_name"), "service": ("worker", "service"),
             "durable_object_namespace": ("worker", "script_name")}
    protected = set()
    for env in (config, config["env"]["staging"]):
        worker = env["name"]
        protected.add(("worker", worker))
        protected.update(("r2", bucket["bucket_name"]) for bucket in env["r2_buckets"])
        for consumer in env["queues"]["consumers"]:
            protected.update(("queue", consumer[field]) for field in ("queue", "dead_letter_queue"))
        settings = cf.read(f"workers/scripts/{worker}/settings")
        if settings is None:
            continue
        bindings = settings.get("bindings")
        if not isinstance(bindings, list):
            raise RuntimeError(f"Invalid bindings for protected Worker {worker}")
        for binding in bindings:
            if binding["type"] in kinds:
                kind, field = kinds[binding["type"]]
                # With no script_name, a Durable Object lives in the binding Worker.
                destination = binding.get(field)
                if destination is None and field == "script_name":
                    destination = worker
                if not isinstance(destination, str) or not destination:
                    raise RuntimeError(f"Invalid {binding['type']} binding for protected Worker {worker}")
                protected.add((kind, destination))

    names = {item["name"] for item in items if item["kind"] == "worker"}
    for domain in cf.get_all("workers/domains"):
        if domain.get("service") in names:
            raise RuntimeError(f"workers.dev-only test Worker {domain['service']} has a custom domain")
    for item in items:
        kind, name, resource_id = item["kind"], item["name"], item["id"]
        if (kind, resource_id) in protected or (kind, name) in protected:
            raise RuntimeError(f"Test site includes a protected {kind} resource")
        if not re.fullmatch(re.escape(prefix) + r"[a-z0-9]{1,40}(?:-[a-z0-9-]+)?", name):
            raise RuntimeError(f"Invalid test-site {kind} name")
        if not re.fullmatch(r"[a-zA-Z0-9_-]+", resource_id):
            raise RuntimeError(f"Invalid test-site {kind} identifier")
        if kind == "worker" and cf.get_all(f"workers/scripts/{name}/routes"):
            raise RuntimeError(f"workers.dev-only test Worker {name} has a Worker route")

def report_inventory(cf, items, due):
    for item in sorted(items, key=lambda item: (ORDER[item["kind"]], item["name"])):
        kind, name = item["kind"], item["name"]
        action = "would delete" if due else "keep"
        print(f"  {action} {kind} {name}")
        if kind == "worker":
            # The Secrets API returns names and types. Log only the names.
            secrets = cf.get_all(f"workers/scripts/{name}/secrets")
            if secrets:
                print(f"    Worker secrets {json.dumps(sorted(secret['name'] for secret in secrets))}")

def cleanup(cf, key, items):
    try:
        detach_queues(cf, items)
    except (RuntimeError, OSError) as exc:
        print(f"  FAILED queue detach for {key}: {exc}")
        return 0, 1
    deleted = 0
    for item in sorted(items, key=lambda item: ORDER[item["kind"]]):
        try:
            ok, code, _ = remove(cf, item)
        except (RuntimeError, OSError) as exc:
            print(f"  FAILED {item['kind']} {item['name']}: {exc}")
            return deleted, 1
        print(f"  {'deleted' if ok else 'FAILED'} {item['kind']} {item['name']} ({code})")
        if not ok:
            return deleted, 1
        deleted += 1
    return deleted, 0

def verify_cleanup(cf, prefix, include_databases, keys, failed):
    remaining = inventory(cf, prefix, read_kv=False, include_databases=include_databases)
    pending = sum(site_key(item["name"], prefix) in keys for item in remaining)
    for delay in PROPAGATION_DELAYS:
        if failed or not pending:
            break
        time.sleep(delay)
        remaining = inventory(cf, prefix, read_kv=False, include_databases=include_databases)
        pending = sum(site_key(item["name"], prefix) in keys for item in remaining)
    return len(remaining), pending

def delete_site(cf, prefix, key, include_databases, allow_storage_leftovers=False):
    target = prefix + key
    items = [item for item in inventory(cf, prefix, read_kv=False, include_databases=include_databases)
             if site_key(item["name"], prefix) == target]
    if items:
        check_scope(cf, prefix, items)
        report_inventory(cf, items, True)
    _, failed = cleanup(cf, target, items)
    _, remaining = verify_cleanup(cf, prefix, include_databases, {target}, failed)
    print(f"{target}: {remaining} resources remaining")
    if not (failed or remaining):
        return 0
    if allow_storage_leftovers:
        # Buckets are deleted last, so a leftover bucket means the Worker, queues and
        # KV are gone. A private bucket serves nothing; the daily sweep removes it.
        left = [item for item in inventory(cf, prefix, read_kv=False, include_databases=include_databases)
                if site_key(item["name"], prefix) == target]
        if left and all(item["kind"] == "r2" for item in left):
            print(f"::warning::{target}: {len(left)} private bucket(s) left for the daily sweep")
            return 0
    return 1

def main(argv=None, cf=None, now=None, pr_lookup=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--project", required=True)
    ap.add_argument("--apply", action="store_true")
    ap.add_argument("--idle-hours", type=float, default=24)
    ap.add_argument("--max-hours", type=float, default=24)
    ap.add_argument("--only", help="limit to one site key or resource name")
    ap.add_argument("--delete-key", help="delete one site immediately and check that all its resources are gone")
    ap.add_argument("--no-databases", action="store_true", help="skip D1 and Hyperdrive for Workers-only sites")
    ap.add_argument("--allow-storage-leftovers", action="store_true",
                    help="with --delete-key, warn instead of failing when only private R2 buckets remain")
    a = ap.parse_args(argv)
    if not re.fullmatch(r"[a-z0-9]{2,20}", a.project):
        raise SystemExit("project must be 2-20 lower-case letters/digits")
    prefix = f"ts-{a.project}-"
    if a.delete_key is not None:
        validate_key(a.delete_key)
        if not a.apply or a.only:
            ap.error("--delete-key requires --apply and cannot be used with --only")
    cf = cf or Cloudflare(os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"])
    if a.delete_key is not None:
        return delete_site(cf, prefix, a.delete_key, not a.no_databases, a.allow_storage_leftovers)
    now = now or dt.datetime.now(dt.timezone.utc)
    if pr_lookup is None:
        repo, gh = os.environ.get("GITHUB_REPOSITORY", ""), os.environ.get("GITHUB_TOKEN", "")
        pr_lookup = (lambda n: pr_state(repo, n, gh)) if repo and gh else (lambda n: None)
    items = inventory(cf, prefix, now, include_databases=not a.no_databases)
    groups = {}
    for i in items:
        groups.setdefault(site_key(i["name"], prefix), []).append(i)
    if a.only:
        groups = {key: items for key, items in groups.items()
                  if a.only == key or any(i["name"] == a.only for i in items)}
    doomed = decide(groups, now, a.idle_hours, a.max_hours, pr_lookup)
    scoped = [item for items in groups.values() for item in items]
    if scoped:
        check_scope(cf, prefix, scoped)
    for key in sorted(groups):
        print(f"{key}: {len(groups[key])} resources, " + (f"DELETE ({doomed[key]})" if key in doomed else "keep"))
        report_inventory(cf, groups[key], key in doomed)
    deleted = failed = due_remaining = 0
    if a.apply:
        for key, items in groups.items():
            if key in doomed:
                site_deleted, site_failed = cleanup(cf, key, items)
                deleted += site_deleted
                failed += site_failed
            elif not any(item["created"] for item in items):
                # KV listings have no creation stamp. Track first sight only for
                # orphaned namespaces that have no dated resource in their site.
                for item in items:
                    if item["kind"] == "kv":
                        cf.kv_seen(item["id"], now, mark=True)
        remaining, due_remaining = verify_cleanup(cf, prefix, not a.no_databases, doomed, failed)
        print(f"verified inventory: {remaining} test resources remaining, {due_remaining} due")
    print(f"summary: {len(groups)} test sites, {len(doomed)} due, {deleted} resources deleted, {failed} failed")
    return int(bool(failed or due_remaining))

if __name__ == "__main__":
    try:
        sys.exit(main())
    except RuntimeError as error:
        sys.exit(str(error))
