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
    config["main"] = str(root / config["main"])
    config["find_additional_modules"] = True
    kv_id = required("CREDENTIALS_KV_ID")
    if not re.fullmatch(r"[a-f0-9]{32}", kv_id):
        raise SystemExit("Invalid CREDENTIALS_KV_ID")
    config["kv_namespaces"][0]["id"] = kv_id
    config["vars"]["DEPLOY_COMMIT"] = required("GITHUB_SHA")
    return config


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
    for attempt in range(6):
        status, health = request(base_url, "/health")
        if status != 404:
            break
        time.sleep(5)  # A new workers.dev route can take a few seconds to appear.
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
    base_url = f"https://{config['name']}.{subdomain}.workers.dev"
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


if __name__ == "__main__":
    main()
