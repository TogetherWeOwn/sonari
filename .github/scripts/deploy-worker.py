"""Deploy the staged Worker package and smoke-test its version and auth."""

from contextlib import closing
from http.client import HTTPException, HTTPSConnection
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.parse
import urllib.request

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


def request(base_url, path, key=None):
    headers = {"Authorization": "Bearer " + key} if key is not None else {}
    host = urllib.parse.urlsplit(base_url).netloc
    try:
        with closing(HTTPSConnection(host, timeout=30)) as connection:
            connection.request("GET", path, headers=headers)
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


def cloudflare(path):
    account = required("CLOUDFLARE_ACCOUNT_ID")
    req = urllib.request.Request(
        f"https://api.cloudflare.com/client/v4/accounts/{account}{path}",
        headers={"Authorization": "Bearer " + required("CLOUDFLARE_API_TOKEN")},
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as response:
            value = json.loads(response.read(MAX_RESPONSE_BYTES))
    except (OSError, HTTPException, ValueError):
        raise SystemExit(f"Cloudflare check failed for {path.split('?')[0]}") from None
    if not isinstance(value, dict) or value.get("success") is not True:
        raise SystemExit(f"Cloudflare check failed for {path.split('?')[0]}")
    return value.get("result")


def verify_production_routing(name, hostname):
    subdomain = cloudflare(f"/workers/scripts/{name}/subdomain")
    if not isinstance(subdomain, dict) or subdomain.get("enabled") is not False or subdomain.get(
        "previews_enabled"
    ) is not False:
        raise SystemExit("Production workers.dev or preview URLs are still enabled")
    domains = cloudflare("/workers/domains?" + urllib.parse.urlencode({"hostname": hostname}))
    if not isinstance(domains, list) or [
        (domain.get("hostname"), domain.get("service")) for domain in domains
    ] != [(hostname, name)]:
        raise SystemExit("Production custom domain is not attached to the production Worker")
    print(f"{hostname} attached to {name}; workers.dev=off previews=off")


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
        failure = catalog.get("error")
        if not isinstance(failure, str) or not re.fullmatch(r"[a-z_]{1,64}", failure):
            failure = "unexpected_catalog_response"
        raise SystemExit(
            f"{base_url} health=200 unknown_key=401 request_id={request_id(denied)} "
            f"catalog smoke failed (HTTP {status}, {failure})"
        )
    print(f"{base_url} {sha} health=200 search=200 items={len(items)} unknown_key=401 request_id={request_id(denied)}")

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
    print(f"{base_url} {sha} session=200 non_owner=403")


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
    for name in ("API_KEYS", "UPSTREAM_USER_AUTH_TOKEN"):
        if value := os.environ.get(name):
            secrets[name] = value
    required("CLOUDFLARE_API_TOKEN")
    required("CLOUDFLARE_ACCOUNT_ID")
    sha = config["vars"]["DEPLOY_COMMIT"]
    workers_dev_url = f"https://{config['name']}.{subdomain}.workers.dev"
    hostname = None if environment == "staging" else config["routes"][0]["pattern"]
    base_url = f"https://{hostname}" if hostname else workers_dev_url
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


if __name__ == "__main__":
    main()
