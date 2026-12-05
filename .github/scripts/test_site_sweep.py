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
  * its PR is merged or closed;
  * nothing under it changed for --idle-hours (default 24);
  * it is older than --max-hours (default 72), counted from first creation;
    a longer-lived site is deleted and recreated, never kept.
A ts- Worker with a custom domain breaks the workers.dev-only rule: the domain
is detached, the site deleted, and the run exits 2 so it shows red.

Env: CLOUDFLARE_API_TOKEN, CLOUDFLARE_ACCOUNT_ID, GITHUB_TOKEN (PR lookups),
GITHUB_REPOSITORY. Dry run unless --apply (a dry run still writes the
first-seen marker key `__ts_sweep_seen` into ts- KV namespaces).
"""
import argparse, datetime as dt, json, os, re, sys, time, urllib.error, urllib.parse, urllib.request, uuid

CF = "https://api.cloudflare.com/client/v4"
PROPAGATION_DELAYS = (2, 4, 8, 16, 30, 30)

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
            if code != 200 or body.get("success") is False:
                raise RuntimeError(f"GET {path}: {code} {str(body)[:200]}")
            res = body.get("result") or []
            if isinstance(res, dict):  # R2 buckets
                res = res.get(key or "buckets", [])
            first = json.dumps(res[0], sort_keys=True) if res else None
            if not res or first in seen:  # empty, or an endpoint that ignores paging
                return out
            seen.add(first)
            out += res
            info = body.get("result_info") or {}
            cursor = info.get("cursor")
            if cursor:
                continue
            if len(res) < 100 or (info.get("total_count") is not None and len(out) >= info["total_count"]):
                return out
            page += 1
    def kv_seen(self, ns_id, now):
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
        c, _ = self.http("PUT", url, self.t, json.dumps({"seen": now.strftime("%Y-%m-%dT%H:%M:%SZ")}).encode(), "text/plain")
        return now if c == 200 else None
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

def inventory(cf, prefix, now=None, *, mark_kv=True, include_databases=True):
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
            seen = cf.kv_seen(k["id"], now or dt.datetime.now(dt.timezone.utc)) if mark_kv else None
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
    code, body = http("GET", f"https://api.github.com/repos/{repo}/pulls/{number}", token)
    if code != 200:
        return None
    return "merged" if body.get("merged_at") else body.get("state")

def decide(groups, now, idle_h, max_h, pr_lookup, only=None):
    """groups: key -> items. Returns key -> reason for keys to delete."""
    out = {}
    for key, items in groups.items():
        if only and key != only and not any(i["name"] == only for i in items):
            continue
        times_c = [i["created"] for i in items if i["created"]]
        times_m = [i["modified"] or i["created"] for i in items if (i["modified"] or i["created"])]
        m = re.search(r"-pr(\d+)$", key)  # key has no hyphen after the prefix
        state = pr_lookup(int(m.group(1))) if m else None
        if state in ("merged", "closed"):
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
        ok, code, body = cf.delete(f"r2/buckets/{item['id']}")
        if not ok:  # not empty: expire everything so the next sweep can delete it
            cf.http("PUT", f"{CF}/accounts/{cf.a}/r2/buckets/{item['id']}/lifecycle", cf.t,
                    {"rules": [{"id": "ts-sweep-expire", "enabled": True, "conditions": {"prefix": ""},
                                "deleteObjectsTransition": {"condition": {"type": "Age", "maxAge": 86400}},
                                "abortMultipartUploadsTransition": {"condition": {"type": "Age", "maxAge": 86400}}}]})
        return ok, code, body
    raise ValueError(k)

def custom_domain_breaches(cf, prefix):
    try:
        doms = cf.get_all("workers/domains")
    except RuntimeError as e:
        print(f"::warning::custom-domain check could not run: {e}")
        return []
    return [d for d in doms if str(d.get("service", "")).startswith(prefix)]

def cleanup(cf, key, items, *, empty_buckets=False):
    try:
        detach_queues(cf, items)
    except (RuntimeError, OSError) as exc:
        print(f"  FAILED queue detach for {key}: {exc}")
        return 0, 1
    deleted = 0
    for item in sorted(items, key=lambda item: ORDER[item["kind"]]):
        ok, code, _ = remove(cf, item)
        if item["kind"] == "r2" and code == 409:
            if not empty_buckets:
                print(f"  pending r2 {item['name']}: not empty, set to expire in 1 day; next sweep deletes it")
                continue
            path = f"r2/buckets/{item['id']}/objects"
            for entry in cf.get_all(path, key="objects"):
                object_key = entry.get("key")
                if not isinstance(object_key, str) or object_key in ("", ".", ".."):
                    raise SystemExit("Invalid test-site R2 object key")
                cf.delete(f"{path}/{urllib.parse.quote(object_key, safe='')}")
            ok, code, _ = remove(cf, item)
        print(f"  {'deleted' if ok else 'FAILED'} {item['kind']} {item['name']} ({code})")
        if not ok:
            return deleted, 1
        deleted += 1
    return deleted, 0

def delete_site(cf, prefix, key, include_databases):
    target = prefix + key

    def resources():
        return [item for item in inventory(cf, prefix, mark_kv=False, include_databases=include_databases)
                if site_key(item["name"], prefix) == target]

    _, failed = cleanup(cf, target, resources(), empty_buckets=True)
    remaining = resources()
    if not failed:
        # A successful deletion can still be visible to the inventory endpoints briefly.
        for delay in PROPAGATION_DELAYS:
            if not remaining:
                break
            time.sleep(delay)
            remaining = resources()
    print(f"{target}: {len(remaining)} resources remaining")
    return 1 if failed or remaining else 0

def main(argv=None, cf=None, now=None, pr_lookup=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("--project", required=True)
    ap.add_argument("--apply", action="store_true")
    ap.add_argument("--idle-hours", type=float, default=24)
    ap.add_argument("--max-hours", type=float, default=72)
    ap.add_argument("--only", help="limit to one site key or resource name")
    ap.add_argument("--delete-key", help="delete one site immediately and check that all its resources are gone")
    ap.add_argument("--no-databases", action="store_true", help="skip D1 and Hyperdrive for Workers-only sites")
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
        return delete_site(cf, prefix, a.delete_key, not a.no_databases)
    now = now or dt.datetime.now(dt.timezone.utc)
    if pr_lookup is None:
        repo, gh = os.environ.get("GITHUB_REPOSITORY", ""), os.environ.get("GITHUB_TOKEN", "")
        pr_lookup = (lambda n: pr_state(repo, n, gh)) if repo and gh else (lambda n: None)
    rc = 0
    for d in custom_domain_breaches(cf, prefix):
        if a.only and site_key(str(d.get("service")), prefix) != site_key(a.only, prefix):
            continue
        print(f"BREACH workers.dev-only: {d.get('service')} has custom domain {d.get('hostname')}; detaching")
        if a.apply:
            cf.delete(f"workers/domains/{d['id']}")
        rc = 2
    items = inventory(cf, prefix, now, include_databases=not a.no_databases)
    groups = {}
    for i in items:
        groups.setdefault(site_key(i["name"], prefix), []).append(i)
    doomed = decide(groups, now, a.idle_hours, a.max_hours, pr_lookup, a.only)
    for key in sorted(groups):
        print(f"{key}: {len(groups[key])} resources, " + (f"DELETE ({doomed[key]})" if key in doomed else "keep"))
    deleted = failed = 0
    for key in doomed:
        if a.apply:
            site_deleted, site_failed = cleanup(cf, key, groups[key])
            deleted += site_deleted
            failed += site_failed
        else:
            for it in sorted(groups[key], key=lambda i: ORDER[i["kind"]]):
                print(f"  would delete {it['kind']} {it['name']}")
    print(f"summary: {len(groups)} test sites, {len(doomed)} due, {deleted} resources deleted, {failed} failed")
    if failed:
        rc = rc or 1
    return rc

if __name__ == "__main__":
    sys.exit(main())
