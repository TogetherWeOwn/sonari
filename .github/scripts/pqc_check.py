"""Release check for post-quantum key exchange.

  static               Fail if the workspace locks its own TLS client. The Worker must keep
                       using Cloudflare's fetch, which negotiates hybrid X25519MLKEM768.
                       Pass --guard-product P to also run the host's t3-pqc-tls-guard.
  live BASE_URL        Fail unless the deployed Worker's own fetch() to the Cloudflare
                       research trace reports a hybrid post-quantum key exchange.
                       Reads OWNER_API_KEY.

The zone's Cloudflare-to-origin key exchange is not read from the API: the legacy
origin_post_quantum_encryption setting is a no-op, and Automatic key exchange governs
origin connections and Worker fetch() alike, so the live trace is the effective proof.

Classic X25519 stays available as a fallback; these checks only prove PQ is offered.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import tomllib
import urllib.parse
from contextlib import closing
from http.client import HTTPException, HTTPSConnection
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
# Crates that would bring a TLS stack into the Worker instead of Cloudflare's fetch.
TLS_CLIENTS = {
    "boring", "boring-sys", "hyper-rustls", "hyper-tls", "native-tls", "openssl",
    "openssl-sys", "reqwest", "rustls", "tokio-native-tls", "tokio-rustls", "ureq",
}
GUARD = "/home/ubuntu/t3-handoff/bin/t3-pqc-tls-guard"
MAX_BYTES = 64 * 1024


def locked_tls_clients(lock_text):
    names = set(re.findall(r'^name = "([^"]+)"$', lock_text, re.M))
    return sorted(names & TLS_CLIENTS)


def static(guard_product=None):
    found = locked_tls_clients((ROOT / "Cargo.lock").read_text())
    if found:
        raise SystemExit(f"PQC static: own TLS client locked: {', '.join(found)}")
    if any(ROOT.glob("**/Dockerfile*")):
        raise SystemExit("PQC static: a Dockerfile would bring its own TLS stack")
    print("PQC static: no TLS client crate locked; outbound TLS is Cloudflare fetch")
    if guard_product:
        guard = shutil.which("t3-pqc-tls-guard") or GUARD
        if not Path(guard).exists():
            raise SystemExit("PQC static: t3-pqc-tls-guard not found")
        subprocess.run([guard, "--product", guard_product], check=True)


def get_json(host, path, token):
    try:
        with closing(HTTPSConnection(host, timeout=30)) as connection:
            connection.request("GET", path, headers={"Authorization": "Bearer " + token})
            response = connection.getresponse()
            status, body = response.status, response.read(MAX_BYTES + 1)
    except (OSError, HTTPException, ValueError):
        # Never echo the exception: it can carry the request headers.
        return None, {}
    try:
        value = json.loads(body) if len(body) <= MAX_BYTES else {}
    except (ValueError, UnicodeError, RecursionError):
        value = {}
    return status, value if isinstance(value, dict) else {}


# Only these values are ever printed; anything else from a response becomes a fixed label.
PQ_KEX = {"X25519MLKEM768", "X25519Kyber768Draft00"}
CLASSIC_KEX = {"X25519", "P-256", "P-384", "P-521"}
TLS_LABELS = {"TLSv1.3", "TLSv1.2"}


def label(value, allowed):
    return value if isinstance(value, str) and value in allowed else "unexpected"


def owner_hosts():
    """This Worker's own hosts: the production domain and, when WORKERS_DEV_SUBDOMAIN is set,
    the staging Worker's exact workers.dev address."""
    config = tomllib.loads((ROOT / "workers/api/wrangler.toml").read_text())
    hosts = {route["pattern"] for route in config.get("routes", [])}
    subdomain = os.environ.get("WORKERS_DEV_SUBDOMAIN", "")
    if re.fullmatch(r"[a-z0-9-]+", subdomain):
        hosts.add(f"{config['env']['staging']['name']}.{subdomain}.workers.dev")
    return hosts


def live(base_url, owner):
    """Returns (ok, message) for the Worker's outbound key exchange."""
    parts = urllib.parse.urlsplit(base_url)
    host = parts.hostname or ""
    # The owner key only goes to this Worker's own hosts: no userinfo, no port, no other Worker.
    if parts.scheme != "https" or parts.netloc != host or host not in owner_hosts():
        return False, "PQC live: base URL is not an owned Worker host"
    status, trace = get_json(host, "/v1/ops/tls", owner)
    if status != 200:
        return False, f"PQC live: /v1/ops/tls failed (HTTP {status if isinstance(status, int) else 'none'})"
    kex = label(trace.get("kex"), PQ_KEX | CLASSIC_KEX)
    tls = label(trace.get("tls"), TLS_LABELS)
    if kex in PQ_KEX and trace.get("post_quantum") is True:
        return True, f"PQC live: Worker fetch kex={kex} tls={tls}"
    if kex in CLASSIC_KEX:
        return False, f"PQC live: CLASSIC-ONLY Worker fetch kex={kex} tls={tls}"
    # No recognised group: the check saw no key exchange, so it proves nothing either way.
    return False, f"PQC live: INCONCLUSIVE Worker fetch kex=unexpected tls={tls}"


def main():
    args = sys.argv[1:]
    if args[:1] == ["static"]:
        product = args[2] if args[1:2] == ["--guard-product"] and len(args) == 3 else None
        if len(args) not in (1, 3) or (len(args) == 3 and product is None):
            raise SystemExit(__doc__)
        static(product)
        return
    if len(args) != 2 or args[0] != "live":
        raise SystemExit(__doc__)
    ok, message = live(args[1], os.environ.get("OWNER_API_KEY", ""))
    print(message)
    if not ok:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
