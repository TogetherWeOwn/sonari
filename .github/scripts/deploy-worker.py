"""Deploy the staged Worker package and smoke-test its version and auth."""

from contextlib import closing
from http.client import HTTPSConnection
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
    elif config.get("workers_dev") is not False or len(custom_domains(config)) != 1:
        raise SystemExit("Production must serve only its custom domain")
    config["main"] = str(root / config["main"])
    config["find_additional_modules"] = True
    kv_id = required("CREDENTIALS_KV_ID")
    if not re.fullmatch(r"[a-f0-9]{32}", kv_id):
        raise SystemExit("Invalid CREDENTIALS_KV_ID")
    config["kv_namespaces"][0]["id"] = kv_id
    config["vars"]["DEPLOY_COMMIT"] = required("GITHUB_SHA")
    return config


def custom_domains(config):
    return [
        route["pattern"] for route in config.get("routes", [])
        if isinstance(route, dict) and route.get("custom_domain") is True
    ]


def request(base_url, path, key=None):
    headers = {"Authorization": "Bearer " + key} if key is not None else {}
    host = urllib.parse.urlsplit(base_url).netloc
    with closing(HTTPSConnection(host, timeout=30)) as connection:
        connection.request("GET", path, headers=headers)
        response = connection.getresponse()
        try:
            return response.status, json.load(response)
        except (ValueError, UnicodeError):
            return response.status, {}


def health_check(base_url):
    # A new custom domain can take a short while to issue its certificate.
    for attempt in range(12):
        if attempt:
            time.sleep(10)
        try:
            status, health = request(base_url, "/health")
        except OSError:
            if attempt == 11:
                raise
            continue
        if status == 200:
            break
    return status, health


def smoke(base_url, owner, sha):
    status, health = health_check(base_url)
    if status != 200 or health.get("ok") is not True or health.get("commit") != sha:
        raise SystemExit(f"Health smoke failed for {base_url} (HTTP {status})")
    path = "/v1/search?" + urllib.parse.urlencode({"q": "miles davis", "type": "album"})
    status, denied = request(base_url, path, "deploy-smoke-unknown-key")
    if status != 401 or not denied.get("request_id") or denied.get("error") != "unauthorized":
        raise SystemExit(f"Unknown key smoke failed for {base_url} (HTTP {status})")
    status, catalog = request(base_url, path, owner)
    items = catalog.get("items")
    if status != 200 or not isinstance(items, list) or not items or not all(
        isinstance(item.get("id"), str) and item.get("title") and "quality" in item
        for item in items
    ):
        failure = catalog.get("error", "unexpected_catalog_response")
        raise SystemExit(
            f"{base_url} health=200 unknown_key=401 request_id={denied['request_id']} "
            f"catalog smoke failed (HTTP {status}, {failure})"
        )
    print(f"{base_url} {sha} health=200 search=200 items={len(items)} unknown_key=401 request_id={denied['request_id']}")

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
    for name in ("API_KEYS", "UPSTREAM_USER_AUTH_TOKEN"):
        if value := os.environ.get(name):
            secrets[name] = value
    required("CLOUDFLARE_API_TOKEN")
    required("CLOUDFLARE_ACCOUNT_ID")
    sha = config["vars"]["DEPLOY_COMMIT"]
    workers_dev_url = f"https://{config['name']}.{subdomain}.workers.dev"
    base_url = workers_dev_url if environment == "staging" else f"https://{custom_domains(config)[0]}"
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
    smoke(base_url, secrets["OWNER_API_KEY"], sha)
    if environment == "production":
        try:
            status, health = request(workers_dev_url, "/health")
        except OSError:
            status, health = None, {}
        if status == 200 or health.get("ok") is True:
            raise SystemExit("Production still answers on its workers.dev address")
        print(f"{workers_dev_url} disabled (HTTP {status})")


if __name__ == "__main__":
    main()
