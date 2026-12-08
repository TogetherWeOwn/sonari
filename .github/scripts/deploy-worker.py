"""Deploy the Worker package and smoke-test its version and auth."""

from contextlib import closing
from http.client import HTTPException, HTTPSConnection
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import re
import secrets as random_secrets
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse

import job_contract
import load_test
import session_coexistence
from release_key_policies import parse_policy
from test_site_sweep import Cloudflare, PROPAGATION_DELAYS, delete_site, queue_attachments, validate_key

MAX_RESPONSE_BYTES = 1 << 20
API_KEY = re.compile(r"[A-Za-z0-9_-]{32,256}")
HOSTNAME = re.compile(r"(?=.{1,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}")
REQUEST_ID = re.compile(r"[A-Za-z0-9-]{1,64}")
REHEARSAL_KEYS = {"staging": "rehearsalstaging", "production": "rehearsalprod"}


def required(name):
    value = os.environ.get(name)
    if not value:
        raise SystemExit(f"Missing deployment setting {name}")
    return value


def worker_config(stage, key=None):
    root = Path("workers/api").resolve()
    config = tomllib.loads((root / "wrangler.toml").read_text())
    environments = config.pop("env")
    config.pop("build")
    if stage:
        config.update(environments["staging"])
        config.pop("triggers")
        config.pop("analytics_engine_datasets", None)
        if key is not None:
            validate_key(key)
            config.update(environments["test-site"])
            config["name"] += f"-{key}-api"
            site = config["name"].removesuffix("-api")
            config["r2_buckets"][0]["bucket_name"] = f"{site}-downloads"
            for producer in config["queues"]["producers"]:
                suffix = {"JOBS": "jobs", "JOBS_COPY": "jobs-copy", "JOBS_LIVE": "jobs-live",
                          "JOBS_LIVE_2": "jobs-live-2"}[
                    producer["binding"]
                ]
                producer["queue"] = f"{site}-{suffix}"
            for consumer in config["queues"]["consumers"]:
                suffix = (
                    "jobs-copy" if consumer["queue"].endswith("-copy")
                    else "jobs-live-2" if consumer["queue"].endswith("-live-2")
                    else "jobs-live" if consumer["queue"].endswith("-live")
                    else "jobs"
                )
                consumer.update(queue=f"{site}-{suffix}", dead_letter_queue=f"{site}-jobs-dead")
            for consumer in config["queues"]["consumers"]:
                if not consumer["queue"].endswith("-copy"):
                    consumer["max_concurrency"] = 1
            config["vars"]["QOBUZ_MAX_CONCURRENCY"] = "1"
            # Rate limit counters are keyed by this numeric ID, even across scripts.
            digest = hashlib.sha256(site.encode()).digest()
            config["ratelimits"][0]["namespace_id"] = str(2**30 + int.from_bytes(digest[:4]) % 2**30)
        if config.get("workers_dev") is not True or config.get("routes") != []:
            raise SystemExit("Staging must serve only its workers.dev address")
    else:
        hostname = required("PRODUCTION_HOSTNAME")
        if not HOSTNAME.fullmatch(hostname):
            raise SystemExit("Invalid PRODUCTION_HOSTNAME")
        if (
            config.get("workers_dev") is not False
            or config.get("preview_urls") is not False
            or config.get("routes") != [{"pattern": hostname, "custom_domain": True}]
        ):
            raise SystemExit("Production must serve only its approved custom domain")
    config["main"] = str(root / config["main"])
    config["find_additional_modules"] = True
    if key is None:
        set_kv_id(config, required("CREDENTIALS_KV_ID"))
    sha = required("GITHUB_SHA" if key is None else "TEST_SITE_SHA")
    if key is not None and not re.fullmatch(r"[a-f0-9]{40}", sha):
        raise SystemExit("Test-site deploy requires a full commit SHA")
    config["vars"]["DEPLOY_COMMIT"] = sha
    return config


def set_kv_id(config, kv_id):
    if not isinstance(kv_id, str) or not re.fullmatch(r"[a-f0-9]{32}", kv_id):
        raise SystemExit("Invalid CREDENTIALS_KV_ID")
    config["kv_namespaces"][0]["id"] = kv_id


def provision_site_kv(config):
    title = config["name"].removesuffix("-api") + "-credentials"
    set_kv_id(config, provision_named_kv(title))


def provision_named_kv(title):
    token = required("CLOUDFLARE_API_TOKEN")
    account = required("CLOUDFLARE_ACCOUNT_ID")
    namespaces = Cloudflare(token, account).get_all("storage/kv/namespaces")
    matches = [namespace for namespace in namespaces if namespace.get("title") == title]
    if len(matches) > 1:
        raise SystemExit(f"Multiple KV namespaces named {title}")
    namespace = matches[0] if matches else cloudflare_write(
        "POST", f"/accounts/{account}/storage/kv/namespaces", {"title": title}
    )
    return namespace.get("id")


class SmokeUnreachable(Exception):
    pass


def request(base_url, path, key=None, method="GET", body=None):
    headers = {"Authorization": "Bearer " + key} if key is not None else {}
    if body is not None:
        headers["Content-Type"] = "application/json"
    host = urllib.parse.urlsplit(base_url).netloc
    try:
        with closing(HTTPSConnection(host, timeout=30)) as connection:
            connection.request(method, path, body=body, headers=headers)
            response = connection.getresponse()
            status, body = response.status, response.read(MAX_RESPONSE_BYTES + 1)
    except (OSError, HTTPException, ValueError):
        # Never echo the exception: it can carry the request headers.
        raise SmokeUnreachable from None
    if len(body) > MAX_RESPONSE_BYTES:
        return status, {}
    try:
        value = json.loads(body)
    except (ValueError, UnicodeError):
        return status, {}
    return status, value if isinstance(value, dict) else {}


def error_code(response):
    return job_contract.obj(response.get("error")).get("code")


def request_id(response):
    value = job_contract.obj(response.get("error")).get("request_id")
    return value if isinstance(value, str) and REQUEST_ID.fullmatch(value) else None


CANARY_CHECKS = {"health", "bad_key", "canary_key", "catalog_search", "job_status", "signed_object_head"}


def smoke_canary(base_url, owner, sha):
    status, report = request(base_url, "/v1/ops/smoke-canary", owner, method="POST")
    if status != 200:
        code = error_code(report)
        if code not in (
            "canary_key_unavailable", "canary_response_mismatch", "canary_storage_unavailable",
            "forbidden", "internal_error", "job_ledger_unavailable", "key_registry_unavailable",
            "rate_limit_exceeded", "rate_limit_unavailable",
        ):
            code = "unknown"
        rid = request_id(report) or "missing"
        raise SystemExit(f"Smoke canary failed (HTTP {status}, error={code}, request_id={rid})")
    checks = report.get("checks")
    passed = set()
    if isinstance(checks, list):
        for check in checks:
            if isinstance(check, dict) and check.get("ok") is True:
                name = check.get("name")
                if isinstance(name, str):
                    passed.add(name)
    if (
        report.get("ok") is not True
        or report.get("version") != sha
        or passed != CANARY_CHECKS
    ):
        missing = ", ".join(sorted(CANARY_CHECKS - passed))
        raise SystemExit(f"Smoke canary failed (HTTP {status}, checks missing or failed: {missing})")
    print(f"Smoke canary passed on {sha}: {', '.join(sorted(passed))}")


MISSING = object()


def cloudflare(path, missing_ok=False, missing_code=None):
    """GET a Cloudflare API path on a fixed HTTPS host; redirects are failures.

    With `missing_ok`, an HTTP 404 returns None instead of failing. With `missing_code`,
    only an HTTP 404 carrying that Cloudflare error code returns MISSING."""
    label = path.split("?")[0]
    headers = {"Authorization": "Bearer " + required("CLOUDFLARE_API_TOKEN")}
    try:
        with closing(HTTPSConnection("api.cloudflare.com", timeout=30)) as connection:
            connection.request("GET", "/client/v4" + path, headers=headers)
            response = connection.getresponse()
            status, body = response.status, response.read(MAX_RESPONSE_BYTES + 1)
    except (OSError, HTTPException, ValueError):
        raise SystemExit(f"Cloudflare check failed for {label}") from None
    if missing_ok and status == 404:
        return None
    try:
        value = json.loads(body) if len(body) <= MAX_RESPONSE_BYTES else None
    except ValueError:
        value = None
    if missing_code is not None and status == 404 and isinstance(value, dict):
        errors = value.get("errors")
        if isinstance(errors, list) and any(
            isinstance(error, dict) and error.get("code") == missing_code for error in errors
        ):
            return MISSING
    if status != 200 or not isinstance(value, dict) or value.get("success") is not True:
        raise SystemExit(f"Cloudflare check failed for {label} (HTTP {status})")
    return value.get("result")


class CloudflareServerError(SystemExit):
    """A Cloudflare write that failed with HTTP 5xx and may succeed on retry."""


def cloudflare_write(method, path, body):
    """Send a JSON write to a Cloudflare API path; anything but success is fatal."""
    label = path.split("?")[0]
    headers = {
        "Authorization": "Bearer " + required("CLOUDFLARE_API_TOKEN"),
        "Content-Type": "application/json",
    }
    try:
        with closing(HTTPSConnection("api.cloudflare.com", timeout=30)) as connection:
            connection.request(method, "/client/v4" + path, body=json.dumps(body), headers=headers)
            response = connection.getresponse()
            status, reply = response.status, response.read(MAX_RESPONSE_BYTES + 1)
        value = json.loads(reply) if len(reply) <= MAX_RESPONSE_BYTES else None
    except (OSError, HTTPException, ValueError):
        raise SystemExit(f"Cloudflare update failed for {label}") from None
    if status != 200 or not isinstance(value, dict) or value.get("success") is not True:
        codes = [
            error.get("code") for error in (value or {}).get("errors", []) if isinstance(error, dict)
        ]
        message = f"Cloudflare update failed for {label} (HTTP {status}, codes {codes})"
        raise (CloudflareServerError if status >= 500 else SystemExit)(message)
    return value.get("result")


def create_with_retry(path, body, exists):
    """POST a create, retrying Cloudflare 5xx with backoff. A 5xx can still have
    created the resource, so check `exists()` before each retry."""
    for delay in (*PROPAGATION_DELAYS, None):
        try:
            return cloudflare_write("POST", path, body)
        except CloudflareServerError as error:
            if delay is None:
                raise
            print(f"{error}; retrying in {delay}s")
        time.sleep(delay)
        if exists():
            return None


DAY = 86400
# Private download bucket lifecycle (design section 4): scratch 1 day, cache 7 days, job outputs
# 30 days, abandoned multipart uploads 1 day.
LIFECYCLE = {
    "rules": [
        *(
            {
                "id": f"expire-{prefix.rstrip('/')}",
                "enabled": True,
                "conditions": {"prefix": prefix},
                "deleteObjectsTransition": {"condition": {"type": "Age", "maxAge": days * DAY}},
            }
            for prefix, days in (("tmp/", 1), ("cache/", 7), ("jobs/", 30))
        ),
        {
            "id": "abort-incomplete-uploads",
            "enabled": True,
            "conditions": {"prefix": ""},
            "abortMultipartUploadsTransition": {"condition": {"type": "Age", "maxAge": DAY}},
        },
    ]
}

SITE_LIFECYCLE = {
    "rules": [
        {
            "id": "expire-test-site-objects",
            "enabled": True,
            "conditions": {"prefix": ""},
            "deleteObjectsTransition": {"condition": {"type": "Age", "maxAge": 7 * DAY}},
        },
        LIFECYCLE["rules"][-1],
    ]
}


def verify_lifecycle(name, expected, actual):
    rules = actual.get("rules") if isinstance(actual, dict) else None
    if (
        not isinstance(rules, list)
        or not all(isinstance(rule, dict) and isinstance(rule.get("id"), str) for rule in rules)
        or sorted(rules, key=lambda rule: rule["id"])
        != sorted(expected["rules"], key=lambda rule: rule["id"])
    ):
        raise SystemExit(f"Bucket {name} lifecycle readback differs from the deployment policy")
    print(f"Bucket {name} lifecycle verified: {json.dumps(rules, sort_keys=True)}")


def provision(config, lifecycle=LIFECYCLE):
    """Create job buckets and queues when missing, apply lifecycle rules and prove the
    bucket has no public r2.dev or custom-domain access (guardrail G2)."""
    account = "/accounts/" + required("CLOUDFLARE_ACCOUNT_ID")
    for bucket in config.get("r2_buckets", []):
        name = bucket["bucket_name"]
        # Look the bucket up by name: account bucket listings are paginated.
        def bucket_exists(name=name):
            return cloudflare(f"{account}/r2/buckets/{name}", missing_ok=True) is not None

        if not bucket_exists():
            create_with_retry(f"{account}/r2/buckets", {"name": name}, bucket_exists)
        lifecycle_path = f"{account}/r2/buckets/{name}/lifecycle"
        cloudflare_write("PUT", lifecycle_path, lifecycle)
        verify_lifecycle(name, lifecycle, cloudflare(lifecycle_path))
        managed = cloudflare(f"{account}/r2/buckets/{name}/domains/managed")
        if not isinstance(managed, dict) or managed.get("enabled") is not False:
            raise SystemExit(f"Bucket {name} has public r2.dev access")
        custom = cloudflare(f"{account}/r2/buckets/{name}/domains/custom")
        if not isinstance(custom, dict) or custom.get("domains"):
            raise SystemExit(f"Bucket {name} has a custom domain")
    queues = config.get("queues", {})
    wanted = {
        entry["queue"] for kind in ("producers", "consumers") for entry in queues.get(kind, [])
    }
    wanted.update(
        entry["dead_letter_queue"] for entry in queues.get("consumers", [])
        if "dead_letter_queue" in entry
    )
    if wanted:
        names = queue_names(account, wanted)
        for name in sorted(wanted - names):
            create_with_retry(
                f"{account}/queues",
                {"queue_name": name},
                lambda name=name: name in queue_names(account, {name}),
            )
    print(f"provisioned buckets={len(config.get('r2_buckets', []))} queues={len(wanted)}")


def queue_names(account, wanted):
    """Queue names in the account, stopping early once every wanted name is seen."""
    names = set()
    for page in range(1, 101):
        existing = cloudflare(f"{account}/queues?page={page}&per_page=100") or []
        if not isinstance(existing, list):
            raise SystemExit("Cloudflare queue listing is malformed")
        names |= {queue.get("queue_name") for queue in existing if isinstance(queue, dict)}
        if len(existing) < 100 or wanted <= names:
            return names
    raise SystemExit("Cloudflare queue listing did not end")


def zone_id(hostname):
    labels = hostname.split(".")
    for start in range(len(labels) - 1):
        zones = cloudflare("/zones?" + urllib.parse.urlencode({"name": ".".join(labels[start:])}))
        if isinstance(zones, list) and len(zones) == 1 and isinstance(zones[0], dict):
            zone = zones[0].get("id")
            if isinstance(zone, str) and re.fullmatch(r"[a-f0-9]{32}", zone):
                return zone
    raise SystemExit("Production hostname has no zone")


SCRIPT_NOT_FOUND = 10007


def check_ordinary_routes(name, hostname, deployed):
    """Fail unless the Custom Domain alone serves the hostname and the Worker.

    Wrangler does not remove ordinary routes when the config holds only a
    Custom Domain, and an ordinary route on the hostname takes precedence
    over the Custom Domain, so either would bypass it.
    """
    account = "/accounts/" + required("CLOUDFLARE_ACCOUNT_ID")
    # Before the first deploy the Worker does not exist and its routes lookup answers 403, so
    # only Cloudflare's "script not found" on its settings skips its own routes. After a
    # deploy the Worker must exist and its routes are always read.
    exists = deployed or cloudflare(
        f"{account}/workers/scripts/{name}/settings", missing_code=SCRIPT_NOT_FOUND
    ) is not MISSING
    if exists:
        own = cloudflare(f"{account}/workers/scripts/{name}/routes")
        if own != []:
            raise SystemExit("Production Worker has an ordinary route")
    for route in cloudflare(f"/zones/{zone_id(hostname)}/workers/routes") or []:
        pattern = route.get("pattern") if isinstance(route, dict) else None
        host = pattern.split("/", 1)[0] if isinstance(pattern, str) else None
        if host is None or fnmatch.fnmatchcase(hostname, host.lower()):
            raise SystemExit("An ordinary route intercepts the production hostname")


def verify_production_routing(name, hostname):
    account = "/accounts/" + required("CLOUDFLARE_ACCOUNT_ID")
    subdomain = cloudflare(f"{account}/workers/scripts/{name}/subdomain")
    if not isinstance(subdomain, dict) or subdomain.get("enabled") is not False or subdomain.get(
        "previews_enabled"
    ) is not False:
        raise SystemExit("Production workers.dev or preview URLs are still enabled")
    domains = cloudflare(f"{account}/workers/domains?" + urllib.parse.urlencode({"service": name}))
    if (
        not isinstance(domains, list)
        or [(domain.get("hostname"), domain.get("service")) for domain in domains if isinstance(domain, dict)]
        != [(hostname, name)]
        or len(domains) != 1
        or domains[0].get("previews_enabled") is not False
    ):
        raise SystemExit("Production must have exactly its approved custom domain")
    check_ordinary_routes(name, hostname, deployed=True)
    print(f"{hostname} is the only route to {name}; workers.dev=off previews=off")


class ConcurrencyMismatch(SystemExit):
    """A readback did not match the deployed settings."""


def verify_transfer_concurrency(config):
    """Wait for Worker and Queue settings to propagate, then require an exact match."""
    cf = Cloudflare(required("CLOUDFLARE_API_TOKEN"), required("CLOUDFLARE_ACCOUNT_ID"))
    for delay in PROPAGATION_DELAYS:
        try:
            read_transfer_concurrency(cf, config)
            return
        except ConcurrencyMismatch:
            time.sleep(delay)
    read_transfer_concurrency(cf, config)


def read_transfer_concurrency(cf, config):
    worker = config["name"]
    binding = "QOBUZ_MAX_CONCURRENCY"
    settings = cf.read(f"workers/scripts/{worker}/settings") or {}
    matches = [
        entry.get("text") for entry in settings.get("bindings", [])
        if entry.get("name") == binding and entry.get("type") == "plain_text"
    ]
    if matches != [config["vars"][binding]]:
        raise ConcurrencyMismatch("Worker transfer concurrency readback differs from configuration")

    for consumer in config["queues"]["consumers"]:
        name = consumer["queue"]
        queues = [q for q in cf.get_all("queues") if q.get("queue_name") == name]
        if len(queues) != 1:
            raise ConcurrencyMismatch(f"Could not identify deployed queue {name}")
        readers, _ = queue_attachments(cf, {"name": name, "id": queues[0]["queue_id"]})
        if len(readers) != 1:
            raise ConcurrencyMismatch(f"Expected exactly one consumer on {name}")
        reader = readers[0]
        script = reader.get("script_name") or reader.get("script")
        if not script and reader.get("environment") in (None, "production"):
            script = reader.get("service")
        maximum = consumer["max_concurrency"]
        if (reader.get("type") != "worker" or script != worker
                or (reader.get("settings") or {}).get("max_concurrency") != maximum):
            raise ConcurrencyMismatch(f"Queue concurrency readback differs from configuration for {name}")
        print(f"{worker} {binding}={matches[0]} {name} max_concurrency={maximum}")


def check_test_site_routing(name, deployed=False):
    account = "/accounts/" + required("CLOUDFLARE_ACCOUNT_ID")
    script = f"{account}/workers/scripts/{name}"
    domains = cloudflare(f"{account}/workers/domains?" + urllib.parse.urlencode({"service": name}))
    if domains != []:
        raise SystemExit(f"{name} has a custom domain")
    if not deployed and cloudflare(f"{script}/settings", missing_code=SCRIPT_NOT_FOUND) is MISSING:
        return
    if cloudflare(f"{script}/routes") != []:
        raise SystemExit(f"{name} has an ordinary route")
    if deployed:
        subdomain = cloudflare(f"{script}/subdomain")
        if (
            not isinstance(subdomain, dict)
            or subdomain.get("enabled") is not True
            or subdomain.get("previews_enabled") is not False
        ):
            raise SystemExit(f"{name} must serve only its workers.dev address")


def health_check(base_url, sha):
    # A new custom domain can take a while to issue its certificate, and the
    # previous version can answer until the new one propagates.
    for attempt in range(12):
        if attempt:
            time.sleep(10)
        try:
            status, health = request(base_url, "/health")
        except SmokeUnreachable:
            if attempt == 11:
                raise SystemExit(f"Health smoke could not reach {base_url}") from None
            continue
        if status == 200 and health.get("ok") is True and health.get("commit") == sha:
            break
    return status, health


# Catalog views checked live on every deploy; each must answer 200 with a JSON object.
CATALOG_PATHS = (
    ("/v1/search?q=miles+davis&type=story", "items", list),
    ("/v1/search?q=miles+davis&type=popular", "items", list),
    ("/v1/search?q=USSM19900543&type=isrc", "items", list),
    ("/v1/search/count?q=miles+davis", "albums", int),
    ("/v1/albums/0886443927087", "awards", list),
    ("/v1/tracks/19512574", "replaygain", dict),
    ("/v1/artists/36819", "biography", dict),
    ("/v1/artists/36819/page", "top_tracks", list),
    ("/v1/artists/36819/similar?limit=5", "items", list),
    ("/v1/labels?limit=5", "items", list),
    ("/v1/discover", "new_releases", dict),
    ("/v1/discover/featured?limit=5", "albums", dict),
    ("/v1/featured/types", "items", list),
    ("/v1/playlists/featured?limit=5", "items", list),
    ("/v1/playlists/tags", "items", list),
    ("/v1/me", "plan", dict),
    ("/v1/me/favorites?limit=5", "albums", dict),
    ("/v1/me/favorites/ids", "albums", list),
    ("/v1/me/playlists?limit=5", "items", list),
    ("/v1/me/purchases?limit=5", "albums", dict),
)
def matches(item, expected):
    """`isrc_prefix` must start the candidate's ISRC; other keys compare exactly."""
    for key, value in expected.items():
        if key == "isrc_prefix":
            if not str(item.get("isrc") or "").startswith(value):
                return False
        elif item.get(key) != value:
            return False
    return True


# One live proof per /v1/match lookup type; each must return a candidate with these values.
MATCH_PATHS = (
    ("/v1/match?isrc=USQX91300101", {"isrc": "USQX91300101", "upc": "0886443927087"}),
    ("/v1/match?upc=3618116394219", {"upc": "3618116394219", "track_id": "451640945", "disc_number": 1}),
    # limit=1: the single candidate must be the original (Daft Punk's registrant code), not a cover.
    ("/v1/match?artist=Daft+Punk&title=Get+Lucky&limit=1", {"title": "Get Lucky", "isrc_prefix": "USQX9"}),
)
ISRC_PATH, ISRC = "/v1/search?q=USSM19900543&type=isrc", "USSM19900543"


def smoke_search(base_url, owner, sha):
    status, health = health_check(base_url, sha)
    if status != 200 or health.get("ok") is not True or health.get("commit") != sha:
        raise SystemExit(f"Health smoke failed for {base_url} (HTTP {status})")
    path = "/v1/search?" + urllib.parse.urlencode({"q": "miles davis", "type": "album"})
    # A different edge can briefly return a platform error after /health has seen the Worker.
    # Repeat only this rejected-key probe, which neither authenticates nor calls Qobuz.
    status, denied = request(base_url, path, "deploy-smoke-unknown-key")
    for delay in PROPAGATION_DELAYS:
        if status not in (404, 522) or request_id(denied):
            break
        time.sleep(delay)
        status, denied = request(base_url, path, "deploy-smoke-unknown-key")
    if status != 401 or not request_id(denied) or error_code(denied) != "unauthorized":
        raise SystemExit(f"Unknown key smoke failed for {base_url} (HTTP {status})")
    status, catalog = request(base_url, path, owner)
    items = catalog.get("items")
    if status != 200 or not isinstance(items, list) or not items or not all(
        isinstance(item, dict) and isinstance(item.get("id"), str) and item.get("title") and "quality" in item
        for item in items
    ):
        raise SystemExit(
            f"{base_url} health=200 unknown_key=401 "
            f"catalog smoke failed (HTTP {status})"
        )
    return path, len(items)


def smoke(base_url, owner, sha):
    smoke_search(base_url, owner, sha)
    results = []
    for catalog_path, field, kind in CATALOG_PATHS:
        status, body = request(base_url, catalog_path, owner)
        results.append(f"{catalog_path}={status}")
        # Fixed diagnostics only: response content never reaches the CI log.
        value = body.get(field) if isinstance(body, dict) else None
        if catalog_path == ISRC_PATH and isinstance(value, list):
            exact = value and all(isinstance(item, dict) and item.get("isrc") == ISRC for item in value)
            value = value if exact else None
        if status != 200 and isinstance(body, dict) and error_code(body) == "session_expired":
            raise SystemExit("Qobuz sign-in expired")
        if status != 200 or type(value) is not kind:
            raise SystemExit(f"{base_url} catalog view smoke failed: {catalog_path} (HTTP {status}, bad {field})")
    for match_path, expected in MATCH_PATHS:
        status, body = request(base_url, match_path, owner)
        items = body.get("items") if isinstance(body, dict) else None
        found = isinstance(items, list) and any(
            isinstance(item, dict) and matches(item, expected) for item in items
        )
        if "limit=1" in match_path:
            found = found and len(items) == 1
        if status != 200 or not found:
            raise SystemExit(f"{base_url} match smoke failed: {match_path} (HTTP {status})")
        results.append(f"{match_path}={status}")
    print(f"{base_url} {sha} health=200 search=200 items={len(items)} unknown_key=401")
    print("catalog views: " + " ".join(results))

    for path in ("/", "/docs", "/v1/search"):
        status, denied = request(base_url, path)
        if status != 401 or error_code(denied) != "unauthorized":
            raise SystemExit(f"Anonymous {path} smoke failed (HTTP {status})")
    print(f"{base_url} {sha} anonymous_routes=401")

    session_path = "/v1/session/status"
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, session_path, key)
        if status != 403 or error_code(denied) != "forbidden":
            raise SystemExit(f"Session status authorization smoke failed (HTTP {status})")
    status, session = request(base_url, session_path, owner)
    if (
        status != 200 or session.get("active") is not True
        or type(session.get("refreshed_at_ms")) is not int
        or session.keys() != {"active", "refreshed_at_ms"}
    ):
        failure = error_code(session)
        if failure == "session_expired":
            raise SystemExit("Qobuz sign-in expired")
        raise SystemExit(f"Session status smoke failed (HTTP {status})")
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, "/v1/me", key)
        if status != 403 or error_code(denied) != "forbidden":
            raise SystemExit(f"Owner view authorization smoke failed (HTTP {status})")
    print(f"{base_url} {sha} session=200 non_owner=403")

    job = '{"type":"album","id":"0"}'
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, "/v1/jobs", key, "POST", job)
        if status != 403 or error_code(denied) != "forbidden":
            raise SystemExit(f"Job authorization smoke failed (HTTP {status})")
        status, denied = request(base_url, "/v1/jobs", key)
        if status != 403 or error_code(denied) != "forbidden":
            raise SystemExit(f"Job list authorization smoke failed (HTTP {status})")
    status, page = request(base_url, "/v1/jobs?since=9999-12-31T23:59:59Z&limit=1", owner)
    if status != 200 or page != {"items": [], "next_cursor": None}:
        raise SystemExit(f"Job list smoke failed (HTTP {status})")
    print(f"{base_url} {sha} job_list=200 anonymous_job_list=403")
    missing = "/v1/jobs/00000000-0000-4000-8000-000000000000"
    status, reply = request(base_url, missing, owner)
    if status != 404 or error_code(reply) != "not_found":
        raise SystemExit(f"Job ledger smoke failed (HTTP {status})")
    status, reply = request(base_url, missing + "/files/01-01.flac", owner)
    if status != 403 or error_code(reply) != "link_invalid_or_expired":
        raise SystemExit(f"Job file link smoke failed (HTTP {status})")
    print(f"{base_url} {sha} jobs=403/404 unsigned_link=403")


def deploy(config, secrets, sha, *, quiet=False):
    with tempfile.TemporaryDirectory() as temp:
        config_path = Path(temp, "wrangler.json")
        secrets_path = Path(temp, "secrets.json")
        config_path.write_text(json.dumps(config))
        secrets_path.write_text(json.dumps(secrets))
        deploy_env = {
            key: value for key, value in os.environ.items() if key not in secrets
        }
        try:
            subprocess.run(
                [
                    "npx", "--yes", "wrangler@4.170.0", "deploy", "--config", str(config_path),
                    "--no-bundle", "--secrets-file", str(secrets_path), "--tag", sha,
                ],
                check=True,
                env=deploy_env,
                capture_output=quiet,
                timeout=180 if quiet else None,
            )
        except subprocess.CalledProcessError as error:
            raise SystemExit(f"Worker upload failed for {config['name']} (exit {error.returncode})") from None
        except (OSError, subprocess.TimeoutExpired):
            raise SystemExit(f"Worker upload failed for {config['name']}") from None


def rehearsal_endpoint(site, subdomain):
    if not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", subdomain):
        raise SystemExit("Invalid WORKERS_DEV_SUBDOMAIN")
    name = f"{site}-rehearsal"
    return name, f"https://{name}.{subdomain}.workers.dev"


def deploy_rehearsal_receiver(site, subdomain, compatibility_date, secrets, sha):
    name, base_url = rehearsal_endpoint(site, subdomain)
    check_test_site_routing(name)
    config = {
        "name": name,
        "main": str(Path(__file__).with_name("job_contract_receiver.mjs").resolve()),
        "compatibility_date": compatibility_date,
        "workers_dev": True,
        "preview_urls": False,
        "routes": [],
        "observability": {"enabled": False},
        "kv_namespaces": [{"binding": "REHEARSAL_RECEIPTS"}],
    }
    set_kv_id(config, provision_named_kv(f"{name}-receipts"))
    deploy(config, secrets, sha, quiet=True)
    check_test_site_routing(name, deployed=True)
    receiver = job_contract.Client(base_url)
    job_contract.wait_for_status(receiver, "rehearsal receiver ready", "/ready", secrets["RECEIPT_KEY"], 204)
    print(f"Rehearsal callback URL {base_url}/callback", flush=True)
    return receiver


def rehearsal_policy(raw, label, callback_url, signing_key):
    policies = parse_policy(raw)
    if label not in policies and label != "owner":
        raise ValueError("Rehearsal requires an existing credential policy")
    policy = policies.setdefault(label, {})
    if policy.get("revoked") or (label != "owner" and (
            not policy.get("key_sha256") or "download" not in (policy.get("scopes") or []))):
        raise ValueError("Rehearsal requires an active download credential")
    if policy.get("callback_signing_key") not in (None, signing_key):
        raise ValueError("Rehearsal signing key differs from the credential's configured key")
    urls = policy.setdefault("callback_urls", [])
    if callback_url not in urls:
        urls.append(callback_url)
    policy["callback_signing_key"] = signing_key
    return json.dumps(policies, ensure_ascii=False).encode("utf-8")


def manage_rehearsal(args):
    command, stage, *rest = args
    if stage not in REHEARSAL_KEYS or len(rest) != (2 if command == "rehearsal-policy" else 0):
        raise SystemExit("Expected rehearsal-deploy|rehearsal-cleanup <staging|production> "
                         "or rehearsal-policy <staging|production> <key-label> <output-file>")
    config = tomllib.loads(Path("workers/api/wrangler.toml").read_text())
    prefix = config["env"]["test-site"]["name"] + "-"
    key = REHEARSAL_KEYS[stage]
    if command == "rehearsal-cleanup":
        cf = Cloudflare(required("CLOUDFLARE_API_TOKEN"), required("CLOUDFLARE_ACCOUNT_ID"))
        raise SystemExit(delete_site(cf, prefix, key, include_databases=False))

    site = prefix + key
    subdomain = required("WORKERS_DEV_SUBDOMAIN")
    signing_key = required("CALLBACK_SIGNING_KEY")
    if not API_KEY.fullmatch(signing_key):
        raise SystemExit("CALLBACK_SIGNING_KEY must be 32-256 URL-safe characters")
    if command == "rehearsal-policy":
        label, output = rest
        _, base = rehearsal_endpoint(site, subdomain)
        try:
            policy = rehearsal_policy(required("KEY_POLICIES").encode(), label, f"{base}/callback", signing_key)
            with os.fdopen(os.open(output, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "wb") as file:
                file.write(policy)
        except (ValueError, OSError):
            raise SystemExit("Could not prepare the rehearsal allowlist from the supplied policy, key and output path") from None
        print(f"Prepared {stage} allowlist entry for {base}/callback")
        return

    receipt_key = required("RECEIPT_KEY")
    sha = required("GITHUB_SHA")
    if not API_KEY.fullmatch(receipt_key) or receipt_key == signing_key:
        raise SystemExit("RECEIPT_KEY must be a separate 32-256 character URL-safe key")
    if not re.fullmatch(r"[a-f0-9]{40}", sha):
        raise SystemExit("Rehearsal receiver deploy requires a full commit SHA")
    deploy_rehearsal_receiver(site, subdomain, config["compatibility_date"], {
        "CALLBACK_SIGNING_KEY": signing_key, "RECEIPT_KEY": receipt_key,
    }, sha)


def test_site_contract(config, base_url, owner, sha):
    """Set policy only on an existing keyed test site with the requested build."""
    api = job_contract.Client(base_url)
    health, _ = api.request("contract site build", "/health", None, (200,))
    job_contract.require(health.get("ok") is True and health.get("commit") == sha,
                         "contract site is not running the requested SHA")
    check_test_site_routing(config["name"], deployed=True)
    job_contract.verify_errors(api, owner)
    receiver_name = config["name"].removesuffix("-api") + "-callback"
    receiver = job_contract.Client(base_url.replace(f"//{config['name']}.", f"//{receiver_name}."))
    service_key, signing_key, receipt_key = (random_secrets.token_urlsafe(32) for _ in range(3))
    check_test_site_routing(receiver_name)
    deploy({
        "name": receiver_name,
        "main": str(Path(__file__).with_name("job_contract_receiver.mjs").resolve()),
        "compatibility_date": config["compatibility_date"],
        "workers_dev": True,
        "preview_urls": False,
        "routes": [],
        "observability": {"enabled": False},
        "r2_buckets": [{"binding": "RECEIPTS", "bucket_name": config["r2_buckets"][0]["bucket_name"]}],
    }, {"CALLBACK_SIGNING_KEY": signing_key, "RECEIPT_KEY": receipt_key}, sha, quiet=True)
    check_test_site_routing(receiver_name, deployed=True)
    job_contract.wait_for_status(receiver, "callback receiver ready", "/ready", receipt_key, 204)
    rehearsal = deploy_rehearsal_receiver(config["name"].removesuffix("-api"),
        required("WORKERS_DEV_SUBDOMAIN"), config["compatibility_date"], {
            "CALLBACK_SIGNING_KEY": signing_key, "RECEIPT_KEY": receipt_key,
        }, sha)

    account = required("CLOUDFLARE_ACCOUNT_ID")
    secret_path = f"/accounts/{account}/workers/scripts/{config['name']}/secrets"

    def policy(revoked):
        cloudflare_write("PUT", secret_path, {
            "name": "KEY_POLICIES",
            "type": "secret_text",
            "text": json.dumps({"contract-test": {
                "key_sha256": hashlib.sha256(service_key.encode()).hexdigest(),
                "scopes": ["catalog", "download"],
                "max_jobs_in_flight": 1,
                "callback_urls": [f"{receiver.base}/callback", f"{rehearsal.base}/callback"],
                "callback_signing_key": signing_key,
                "revoked": revoked,
            }}),
        })

    api.request("test key before activation", f"/v1/match?isrc={job_contract.ISRC}", service_key,
                (401,), error="unauthorized")
    revoked = False

    def revoke():
        nonlocal revoked
        policy(True)
        revoked = True

    try:
        policy(False)
        job_contract.wait_for_status(api, "test key activated", f"/v1/match?isrc={job_contract.ISRC}",
                                     service_key, 200)
        job_contract.run(api, owner, service_key, receiver, receipt_key, revoke, rehearsal)
    finally:
        if not revoked:
            revoke()
    print(f"Generic job contract passed for {sha} at {base_url}", flush=True)


def fixture_keys():
    keys = [random_secrets.token_urlsafe(32) for _ in load_test.LABELS]
    policies = {
        label: {
            "key_sha256": hashlib.sha256(key.encode()).hexdigest(),
            "scopes": ["catalog", "download"],
            "max_jobs_in_flight": cap,
        }
        for label, key, cap in zip(load_test.LABELS[1:], keys[1:], load_test.CAPS[1:], strict=True)
    }
    policies["owner"] = {"max_jobs_in_flight": load_test.CAPS[0]}
    return keys, {
        "OWNER_API_KEY": keys[0],
        "KEY_POLICIES": json.dumps(policies),
        "API_KEYS": "[]",
        "QOBUZ_APP_ID": "000000001",
        "QOBUZ_APP_SECRET": "fixture-app",
        "QOBUZ_USER_AUTH_TOKEN": "fixture-user",
    }


def test_site_coexistence(key):
    if not re.fullmatch(r"coexist[a-z0-9]+", key):
        raise SystemExit("Coexistence site key must start with coexist and identify a fresh run")
    config = worker_config(True, key)
    sha, script = config["vars"]["DEPLOY_COMMIT"], config["name"]
    subdomain = required("WORKERS_DEV_SUBDOMAIN")
    if not re.fullmatch(r"[a-z0-9-]+", subdomain):
        raise SystemExit("Invalid WORKERS_DEV_SUBDOMAIN")
    cf = Cloudflare(required("CLOUDFLARE_API_TOKEN"), required("CLOUDFLARE_ACCOUNT_ID"))
    keys, secrets = fixture_keys()
    owner, reader = keys[:2]
    secrets["QOBUZ_USER_AUTH_TOKEN"] = "fixture-coexist-user"
    secrets["KEY_POLICIES"] = json.dumps({"reader": {
        "key_sha256": hashlib.sha256(reader.encode()).hexdigest(),
        "scopes": ["catalog"],
    }})
    base_url = f"https://{script}.{subdomain}.workers.dev"
    prefix = script.removesuffix(f"{key}-api")
    check_test_site_routing(script)
    if cf.read(f"workers/scripts/{script}/settings") is not None:
        raise SystemExit("Coexistence rehearsal requires a fresh Worker")
    try:
        provision_site_kv(config)
        provision(config, SITE_LIFECYCLE)
        deploy(config, secrets, sha)
        check_test_site_routing(script, deployed=True)
        # Wait for the new version before giving the rehearsal its owner key.
        status, health = health_check(base_url, sha)
        if status != 200 or health.get("upstream") != "load-fixtures":
            raise SystemExit("Coexistence rehearsal requires the fixture-only artifact")
        verify_transfer_concurrency(config)
        print(f"Coexistence rehearsal at {base_url} for {sha}", flush=True)
        session_coexistence.exercise(base_url, sha, (owner, reader))
    finally:
        if delete_site(cf, prefix, key, include_databases=False):
            raise SystemExit("Coexistence site cleanup did not pass")


def test_site_load(key):
    if not re.fullmatch(r"load[0-9]+x[0-9]+", key):
        raise SystemExit("Load site key must identify a single run and attempt")
    config = worker_config(True, key)
    sha, script = config["vars"]["DEPLOY_COMMIT"], config["name"]
    subdomain = required("WORKERS_DEV_SUBDOMAIN")
    if not re.fullmatch(r"[a-z0-9-]+", subdomain):
        raise SystemExit("Invalid WORKERS_DEV_SUBDOMAIN")
    cf = Cloudflare(required("CLOUDFLARE_API_TOKEN"), required("CLOUDFLARE_ACCOUNT_ID"))
    keys, secrets = fixture_keys()
    base_url = f"https://{script}.{subdomain}.workers.dev"
    client = load_test.Client(base_url, script, keys)
    report = {
        "commit": sha,
        "site": script,
        "caps": dict(zip(load_test.LABELS, load_test.CAPS, strict=True)),
        "result": "failed",
    }
    report_path = Path(required("LOAD_REPORT_PATH"))

    try:
        check_test_site_routing(script)
        if cf.read(f"workers/scripts/{script}/settings") is not None:
            raise SystemExit("Load test requires a fresh Worker")
        provision_site_kv(config)
        provision(config, SITE_LIFECYCLE)
        deploy(config, secrets, sha)
        check_test_site_routing(script, deployed=True)
        status, health = health_check(base_url, sha)
        if status != 200 or health.get("upstream") != "load-fixtures":
            raise SystemExit("Refusing to send load to a Worker without the fixture marker")
        verify_transfer_concurrency(config)
        start = time.time_ns() // 1_000_000
        load_test.run(client, sha, report)
        end = time.time_ns() // 1_000_000
        report["telemetry"] = load_test.telemetry(
            cf.a, os.environ.get("LOAD_OBSERVABILITY_TOKEN") or cf.t, script, start, end,
            config["limits"]["cpu_ms"], report["jobs"]["track_deliveries"],
        )
        load_test.verify_telemetry(report["telemetry"], report["jobs"]["track_deliveries"])
        report["result"] = "passed"
    except job_contract.ContractError as exc:
        report["failure"] = str(exc)
        raise SystemExit(f"Load test failed: {exc}") from None
    finally:
        report_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
        print(report_path.read_text(), flush=True)


def main():
    args = sys.argv[1:]
    if args and args[0] in ("rehearsal-deploy", "rehearsal-cleanup", "rehearsal-policy"):
        if len(args) < 2:
            raise SystemExit("Specify staging or production for the rehearsal receiver")
        try:
            manage_rehearsal(args)
        except job_contract.ContractError as exc:
            raise SystemExit(f"Rehearsal receiver check failed: {exc}") from None
        return
    if len(args) == 2 and args[0] == "test-site-load":
        test_site_load(args[1])
        return
    if len(args) == 2 and args[0] == "test-site-coexistence":
        try:
            test_site_coexistence(args[1])
        except job_contract.ContractError as exc:
            raise SystemExit(f"Coexistence rehearsal failed: {exc}") from None
        return
    if args == ["production"]:
        environment, key = args[0], None
    elif len(args) == 2 and args[0] in ("test-site", "test-site-contract"):
        environment, key = args
    else:
        raise SystemExit("Expected production, test-site <key>, test-site-contract <key>, "
                         "test-site-load <key>, or test-site-coexistence <key>")
    config = worker_config(environment != "production", key)
    subdomain = required("WORKERS_DEV_SUBDOMAIN")
    if not re.fullmatch(r"[a-z0-9-]+", subdomain):
        raise SystemExit("Invalid WORKERS_DEV_SUBDOMAIN")
    secrets = {"OWNER_API_KEY": required("OWNER_API_KEY")}
    if not API_KEY.fullmatch(secrets["OWNER_API_KEY"]):
        raise SystemExit("OWNER_API_KEY must be 32-256 URL-safe characters")
    # Access secrets are always uploaded: an unset value deploys as empty, so removing a key or
    # policy from CI revokes it instead of leaving the old Worker secret in place.
    secrets["API_KEYS"] = "[]" if key is not None else os.environ.get("API_KEYS") or "[]"
    secrets["KEY_POLICIES"] = "{}" if key is not None else os.environ.get("KEY_POLICIES") or "{}"
    for name in (
        "UPSTREAM_USER_AUTH_TOKEN",
        "QOBUZ_USER_AUTH_TOKEN",
        "QOBUZ_APP_ID",
        "QOBUZ_APP_SECRET",
    ):
        if value := os.environ.get(name):
            secrets[name] = value
    required("CLOUDFLARE_API_TOKEN")
    account_id = required("CLOUDFLARE_ACCOUNT_ID")
    if environment == "production":
        secrets["COST_ANALYTICS_TOKEN"] = required("COST_ANALYTICS_TOKEN")
        config["vars"].update(COST_ACCOUNT_ID=account_id, COST_WORKER_NAME=config["name"])
    sha = config["vars"]["DEPLOY_COMMIT"]
    workers_dev_url = f"https://{config['name']}.{subdomain}.workers.dev"
    hostname = config["routes"][0]["pattern"] if environment == "production" else None
    base_url = f"https://{hostname}" if hostname else workers_dev_url
    if environment == "test-site-contract":
        try:
            test_site_contract(config, base_url, secrets["OWNER_API_KEY"], sha)
        except job_contract.ContractError as exc:
            raise SystemExit(f"Job contract failed: {exc}") from None
        return
    if hostname:
        # A stale route would serve the new version before the readback runs.
        check_ordinary_routes(config["name"], hostname, deployed=False)
    if key is not None:
        check_test_site_routing(config["name"])
        provision_site_kv(config)
        provision(config, SITE_LIFECYCLE)
    else:
        provision(config)
    deploy(config, secrets, sha)
    if hostname:
        verify_production_routing(config["name"], hostname)
    if key is None:
        verify_transfer_concurrency(config)
    try:
        if key is not None:
            check_test_site_routing(config["name"], deployed=True)
            path, count = smoke_search(base_url, secrets["OWNER_API_KEY"], sha)
            status, denied = request(base_url, path)
            if status != 401 or error_code(denied) != "unauthorized":
                raise SystemExit(f"Anonymous search smoke failed for {base_url} (HTTP {status})")
            print(f"{base_url} {sha} health=200 search=200 items={count} anonymous=401 unknown_key=401")
            return
        smoke(base_url, secrets["OWNER_API_KEY"], sha)
        smoke_canary(base_url, secrets["OWNER_API_KEY"], sha)
    except SmokeUnreachable:
        raise SystemExit(f"Smoke request to {base_url} failed") from None
    # Post-quantum readiness is reported, not gated: Cloudflare owns both TLS stacks and
    # classic X25519 stays as the fallback, so a classic result is a follow-up, not a rollback.
    report_pqc(base_url, secrets["OWNER_API_KEY"])


PQC_LINE = re.compile(r"PQC live: [A-Za-z0-9 =./:()_-]{1,120}")


def report_pqc(base_url, owner):
    """The Worker's outbound key exchange, reported but never fatal once the Worker is live."""
    env = {**os.environ, "OWNER_API_KEY": owner}
    try:
        # A child process with a hard timeout: nothing it does can fail or stall this deploy.
        result = subprocess.run(
            [sys.executable, "-I", str(Path(__file__).with_name("pqc_check.py")), "live", base_url],
            env=env, capture_output=True, text=True, timeout=90,
        )
        lines = result.stdout.strip().splitlines()
        message = lines[-1] if lines and PQC_LINE.fullmatch(lines[-1]) else "PQC check did not finish"
        ok = result.returncode == 0
    except (OSError, subprocess.SubprocessError, UnicodeError):
        ok, message = False, "PQC check did not finish"
    print(message if ok else f"::warning::{message}")


if __name__ == "__main__":
    main()
