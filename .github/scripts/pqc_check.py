"""Release check for post-quantum key exchange.

  static               Fail if the workspace locks its own TLS client. The Worker must keep
                       using Cloudflare's fetch, which negotiates hybrid X25519MLKEM768.
                       Pass --guard-product P to also run the host's t3-pqc-tls-guard.
  live BASE_URL        Fail unless the deployed Worker's own fetch() to the Cloudflare
                       research trace reports a hybrid post-quantum key exchange.
                       Reads OWNER_API_KEY.
  origin HOSTNAME      Fail if the zone's Cloudflare-to-origin post-quantum setting is off.
                       Reads CLOUDFLARE_API_TOKEN.

Classic X25519 stays available as a fallback; these checks only prove PQ is offered.
"""

import json
import os
import re
import shutil
import subprocess
import sys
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
    except (ValueError, UnicodeError):
        value = {}
    return status, value if isinstance(value, dict) else {}


def live(base_url, owner):
    """Returns (ok, message) for the Worker's outbound key exchange."""
    host = urllib.parse.urlsplit(base_url).netloc
    status, trace = get_json(host, "/v1/ops/tls", owner)
    if status != 200:
        return False, f"PQC live: {base_url}/v1/ops/tls failed (HTTP {status})"
    kex, tls = trace.get("kex"), trace.get("tls")
    if trace.get("post_quantum") is not True:
        return False, f"PQC live: CLASSIC-ONLY Worker fetch kex={kex} tls={tls}"
    return True, f"PQC live: Worker fetch kex={kex} tls={tls}"


def origin(hostname, token):
    """Returns (ok, message) for the zone's Cloudflare-to-origin PQ setting."""
    labels = hostname.split(".")
    zone = None
    for start in range(len(labels) - 1):
        query = urllib.parse.urlencode({"name": ".".join(labels[start:])})
        status, reply = get_json("api.cloudflare.com", "/client/v4/zones?" + query, token)
        result = reply.get("result")
        if status == 200 and isinstance(result, list) and len(result) == 1:
            zone = result[0].get("id") if isinstance(result[0], dict) else None
            break
    if not isinstance(zone, str) or not re.fullmatch(r"[a-f0-9]{32}", zone):
        return False, f"PQC origin: zone for {hostname} not readable"
    path = f"/client/v4/zones/{zone}/cache/origin_post_quantum_encryption"
    status, reply = get_json("api.cloudflare.com", path, token)
    value = reply.get("result", {}).get("value") if isinstance(reply.get("result"), dict) else None
    if status != 200 or value is None:
        return False, f"PQC origin: setting not readable (HTTP {status})"
    if value not in ("supported", "preferred"):
        return False, f"PQC origin: CLASSIC-ONLY origin_post_quantum_encryption={value}"
    return True, f"PQC origin: origin_post_quantum_encryption={value}"


def main():
    args = sys.argv[1:]
    if args[:1] == ["static"]:
        product = args[2] if args[1:2] == ["--guard-product"] and len(args) == 3 else None
        if len(args) not in (1, 3) or (len(args) == 3 and product is None):
            raise SystemExit(__doc__)
        static(product)
        return
    if len(args) != 2 or args[0] not in ("live", "origin"):
        raise SystemExit(__doc__)
    if args[0] == "live":
        ok, message = live(args[1], os.environ.get("OWNER_API_KEY", ""))
    else:
        ok, message = origin(args[1], os.environ.get("CLOUDFLARE_API_TOKEN", ""))
    print(message)
    if not ok:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
