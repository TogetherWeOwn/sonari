"""Deploy the staged Worker package and smoke-test its version and auth."""

from contextlib import closing
from http.client import HTTPException, HTTPSConnection
import fnmatch
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse

import pqc_check

MAX_RESPONSE_BYTES = 1 << 20
API_KEY = re.compile(r"[A-Za-z0-9_-]{32,256}")
HOSTNAME = re.compile(r"(?=.{1,253}$)([a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}")
REQUEST_ID = re.compile(r"[A-Za-z0-9-]{1,64}")


def required(name):
    value = os.environ.get(name)
    if not value:
        raise SystemExit(f"Missing deployment setting {name}")
    return value


def worker_config(stage):
    root = Path("workers/api").resolve()
    config = tomllib.loads((root / "wrangler.toml").read_text())
    staging = config.pop("env")["staging"]
    config.pop("build")
    if stage:
        config.update(staging)
        config.pop("triggers")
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
    kv_id = required("CREDENTIALS_KV_ID")
    if not re.fullmatch(r"[a-f0-9]{32}", kv_id):
        raise SystemExit("Invalid CREDENTIALS_KV_ID")
    config["kv_namespaces"][0]["id"] = kv_id
    config["vars"]["DEPLOY_COMMIT"] = required("GITHUB_SHA")
    return config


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


def request_id(response):
    value = response.get("request_id")
    return value if isinstance(value, str) and REQUEST_ID.fullmatch(value) else None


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
        raise SystemExit(f"Cloudflare update failed for {label} (HTTP {status}, codes {codes})")
    return value.get("result")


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


def provision(config):
    """Create the job bucket and queue when missing, apply lifecycle rules and prove the
    bucket has no public r2.dev or custom-domain access (guardrail G2)."""
    account = "/accounts/" + required("CLOUDFLARE_ACCOUNT_ID")
    for bucket in config.get("r2_buckets", []):
        name = bucket["bucket_name"]
        # Look the bucket up by name: account bucket listings are paginated.
        if cloudflare(f"{account}/r2/buckets/{name}", missing_ok=True) is None:
            cloudflare_write("POST", f"{account}/r2/buckets", {"name": name})
        cloudflare_write("PUT", f"{account}/r2/buckets/{name}/lifecycle", LIFECYCLE)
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
    if wanted:
        names = set()
        for page in range(1, 101):
            existing = cloudflare(f"{account}/queues?page={page}&per_page=100") or []
            if not isinstance(existing, list):
                raise SystemExit("Cloudflare queue listing is malformed")
            names |= {queue.get("queue_name") for queue in existing if isinstance(queue, dict)}
            if len(existing) < 100 or wanted <= names:
                break
        else:
            raise SystemExit("Cloudflare queue listing did not end")
        for name in sorted(wanted - names):
            cloudflare_write("POST", f"{account}/queues", {"queue_name": name})
    print(f"provisioned buckets={len(config.get('r2_buckets', []))} queues={len(wanted)}")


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


def smoke(base_url, owner, sha):
    status, health = health_check(base_url, sha)
    if status != 200 or health.get("ok") is not True or health.get("commit") != sha:
        raise SystemExit(f"Health smoke failed for {base_url} (HTTP {status})")
    path = "/v1/search?" + urllib.parse.urlencode({"q": "miles davis", "type": "album"})
    status, denied = request(base_url, path, "deploy-smoke-unknown-key")
    if status != 401 or not request_id(denied) or denied.get("error") != "unauthorized":
        raise SystemExit(f"Unknown key smoke failed for {base_url} (HTTP {status})")
    status, catalog = request(base_url, path, owner)
    items = catalog.get("items")
    if status != 200 or not isinstance(items, list) or not items or not all(
        isinstance(item.get("id"), str) and item.get("title") and "quality" in item
        for item in items
    ):
        raise SystemExit(
            f"{base_url} health=200 unknown_key=401 "
            f"catalog smoke failed (HTTP {status})"
        )
    results = []
    for catalog_path, field, kind in CATALOG_PATHS:
        status, body = request(base_url, catalog_path, owner)
        results.append(f"{catalog_path}={status}")
        # Fixed diagnostics only: response content never reaches the CI log.
        value = body.get(field) if isinstance(body, dict) else None
        if catalog_path == ISRC_PATH and isinstance(value, list):
            exact = value and all(isinstance(item, dict) and item.get("isrc") == ISRC for item in value)
            value = value if exact else None
        if status != 200 and isinstance(body, dict) and body.get("error") == "session_expired":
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
        if status != 401 or denied.get("error") != "unauthorized":
            raise SystemExit(f"Anonymous {path} smoke failed (HTTP {status})")
    print(f"{base_url} {sha} anonymous_routes=401")

    session_path = "/v1/session/status"
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, session_path, key)
        if status != 403 or denied.get("error") != "forbidden":
            raise SystemExit(f"Session status authorization smoke failed (HTTP {status})")
    status, session = request(base_url, session_path, owner)
    if (
        status != 200 or session.get("active") is not True
        or type(session.get("refreshed_at_ms")) is not int
        or session.keys() != {"active", "refreshed_at_ms"}
    ):
        failure = session.get("error")
        if failure == "session_expired":
            raise SystemExit("Qobuz sign-in expired")
        raise SystemExit(f"Session status smoke failed (HTTP {status})")
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, "/v1/me", key)
        if status != 403 or denied.get("error") != "forbidden":
            raise SystemExit(f"Owner view authorization smoke failed (HTTP {status})")
    print(f"{base_url} {sha} session=200 non_owner=403")

    job = '{"type":"album","id":"0"}'
    for key in (None, "deploy-smoke-unknown-key"):
        status, denied = request(base_url, "/v1/jobs", key, "POST", job)
        if status != 403 or denied.get("error") != "forbidden":
            raise SystemExit(f"Job authorization smoke failed (HTTP {status})")
    missing = "/v1/jobs/00000000-0000-4000-8000-000000000000"
    status, reply = request(base_url, missing, owner)
    if status != 404 or reply.get("error") != "not_found":
        raise SystemExit(f"Job ledger smoke failed (HTTP {status}, {reply.get('error')})")
    status, reply = request(base_url, missing + "/files/01-01.flac", owner)
    if status != 403 or reply.get("error") != "link_invalid_or_expired":
        raise SystemExit(f"Job file link smoke failed (HTTP {status}, {reply.get('error')})")
    print(f"{base_url} {sha} jobs=403/404 unsigned_link=403")


def main():
    environment = sys.argv[1]
    if environment not in ("staging", "production"):
        raise SystemExit("Expected staging or production")
    config = worker_config(environment == "staging")
    subdomain = required("WORKERS_DEV_SUBDOMAIN")
    if not re.fullmatch(r"[a-z0-9-]+", subdomain):
        raise SystemExit("Invalid WORKERS_DEV_SUBDOMAIN")
    secrets = {"OWNER_API_KEY": required("OWNER_API_KEY")}
    if not API_KEY.fullmatch(secrets["OWNER_API_KEY"]):
        raise SystemExit("OWNER_API_KEY must be 32-256 URL-safe characters")
    # Access secrets are always uploaded: an unset value deploys as empty, so removing a key or
    # policy from CI revokes it instead of leaving the old Worker secret in place.
    secrets["API_KEYS"] = os.environ.get("API_KEYS") or "[]"
    secrets["KEY_POLICIES"] = os.environ.get("KEY_POLICIES") or "{}"
    for name in (
        "UPSTREAM_USER_AUTH_TOKEN",
        "QOBUZ_USER_AUTH_TOKEN",
        "QOBUZ_APP_ID",
        "QOBUZ_APP_SECRET",
    ):
        if value := os.environ.get(name):
            secrets[name] = value
    required("CLOUDFLARE_API_TOKEN")
    required("CLOUDFLARE_ACCOUNT_ID")
    sha = config["vars"]["DEPLOY_COMMIT"]
    workers_dev_url = f"https://{config['name']}.{subdomain}.workers.dev"
    hostname = None if environment == "staging" else config["routes"][0]["pattern"]
    base_url = f"https://{hostname}" if hostname else workers_dev_url
    if hostname:
        # A stale route would serve the new version before the readback runs.
        check_ordinary_routes(config["name"], hostname, deployed=False)
    provision(config)
    with tempfile.TemporaryDirectory() as temp:
        config_path = Path(temp, "wrangler.json")
        secrets_path = Path(temp, "secrets.json")
        config_path.write_text(json.dumps(config))
        secrets_path.write_text(json.dumps(secrets))
        deploy_env = {
            key: value for key, value in os.environ.items() if key not in secrets
        }
        subprocess.run(
            [
                "npx", "--yes", "wrangler@4.170.0", "deploy", "--config", str(config_path),
                "--no-bundle", "--secrets-file", str(secrets_path), "--tag", sha,
            ],
            check=True,
            env=deploy_env,
        )
    if hostname:
        verify_production_routing(config["name"], hostname)
    try:
        smoke(base_url, secrets["OWNER_API_KEY"], sha)
    except SmokeUnreachable:
        raise SystemExit(f"Smoke request to {base_url} failed") from None
    # Post-quantum readiness is reported, not gated: Cloudflare owns both TLS stacks and
    # classic X25519 stays as the fallback, so a classic result is a follow-up, not a rollback.
    report_pqc(base_url, secrets["OWNER_API_KEY"])


def pqc_deadline(signum, frame):
    raise TimeoutError


def report_pqc(base_url, owner):
    """Post-quantum readiness, reported but never fatal once the Worker is live."""
    # Staging has no zone of its own, so both stages read the production zone's setting.
    zone_host = tomllib.loads(Path("workers/api/wrangler.toml").read_text())["routes"][0]["pattern"]
    checks = (
        lambda: pqc_check.live(base_url, owner),
        lambda: pqc_check.origin(zone_host, required("CLOUDFLARE_API_TOKEN")),
    )
    previous = signal.signal(signal.SIGALRM, pqc_deadline)
    try:
        for check in checks:
            signal.alarm(90)
            try:
                ok, message = check()
            except Exception:
                # Never echo the exception: it can carry request headers.
                ok, message = False, "PQC check did not finish"
            finally:
                signal.alarm(0)
            print(message if ok else f"::warning::{message}")
    finally:
        signal.signal(signal.SIGALRM, previous)


if __name__ == "__main__":
    main()
