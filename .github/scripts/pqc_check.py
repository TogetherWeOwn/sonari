"""Release check for post-quantum key exchange.

  static               Fail if the workspace locks its own TLS client. The Worker must keep
                       using Cloudflare's fetch, which negotiates hybrid X25519MLKEM768.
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
import subprocess
import sys
import tomllib
import urllib.parse
from contextlib import closing
from http.client import HTTPException, HTTPSConnection
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TLS_CLIENTS = {
    "boring", "boring-sys", "hyper-rustls", "hyper-tls", "native-tls", "openssl",
    "openssl-sys", "reqwest", "rustls", "tokio-native-tls", "tokio-rustls", "ureq",
}
MAX_BYTES = 64 * 1024


def locked_tls_clients(lock_text):
    names = set(re.findall(r'^name = "([^"]+)"$', lock_text, re.M))
    return sorted(names & TLS_CLIENTS)


# Match literals before looking for comment delimiters inside them. A Rust
# lifetime has no closing apostrophe, so it must not consume the next call.
RUST_NONCODE = re.compile(
    r'//[^\n]*|/\*|\b(?:b|c)?r(?P<hash>#*)".*?"(?P=hash)'
    r'|"(?:[^"\\]|\\.)*"'
    r"|'(?:[^'\\]|\\.)'",
    re.S,
)
BLOCK_BOUNDARY = re.compile(r"/\*|\*/")


def rust_code(source):
    """Keep punctuation and whitespace between tokens, including nested comments."""
    pos = 0
    parts = []
    while match := RUST_NONCODE.search(source, pos):
        parts.append(source[pos:match.start()])
        pos = match.end()
        if match[0] == "/*":
            depth = 1
            for boundary in BLOCK_BOUNDARY.finditer(source, pos):
                depth += 1 if boundary[0] == "/*" else -1
                if not depth:
                    pos = boundary.end()
                    break
            else:
                raise SystemExit("PQC static: unterminated Rust comment")
    parts.append(source[pos:])
    return " ".join(parts)


def static():
    if (ROOT / "Cargo.lock").is_symlink():
        raise SystemExit("PQC static: expected a regular Cargo.lock")
    found = locked_tls_clients((ROOT / "Cargo.lock").read_text())
    if found:
        raise SystemExit(f"PQC static: own TLS client locked: {', '.join(found)}")
    if any(ROOT.glob("**/Dockerfile*")):
        raise SystemExit("PQC static: a Dockerfile would bring its own TLS stack")
    # Keep the platform-only policy across nested workspaces and Rust source.
    # Inherited Git paths can override cwd and select another checkout.
    git_env = os.environ.copy()
    for key in (
        "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ):
        git_env.pop(key, None)
    files = subprocess.check_output(
        ["git", "ls-tree", "-r", "-z", "--full-tree", "HEAD"], cwd=ROOT, env=git_env
    ).decode().split("\0")
    if files[-1] != "":
        raise SystemExit("PQC static: incomplete repository scan")
    saw_lock = False
    for entry in files[:-1]:
        metadata, name = entry.split("\t", 1)
        mode, kind, oid = metadata.split()
        saw_lock |= name == "Cargo.lock"
        path = Path(name)
        if re.search(r"^dockerfile|[._-]dockerfile(?:[._-]|$)", path.name, re.I):
            raise SystemExit("PQC static: a Dockerfile would bring its own TLS stack")
        if path.suffix != ".rs" and path.name != "Cargo.lock":
            continue
        if kind != "blob" or mode not in {"100644", "100755"}:
            raise SystemExit(f"PQC static: expected a regular file at {name}")
        data = subprocess.check_output(
            ["git", "cat-file", "blob", oid], cwd=ROOT, env=git_env
        ).decode()
        if path.name == "Cargo.lock" and locked_tls_clients(data):
            raise SystemExit(f"PQC static: own TLS client in {name}")
        if path.suffix == ".rs" and re.search(
            r"(?:rustls_rustcrypto\s*::\s*(?:r#)?provider|ring\s*::\s*(?:r#)?default_provider|with_protocol_versions)\s*\(",
            rust_code(data),
        ):
            raise SystemExit(f"PQC static: direct TLS configuration in {name}")
    if not saw_lock:
        raise SystemExit("PQC static: incomplete repository scan")
    print("PQC static: no TLS client crate locked, outbound TLS is Cloudflare fetch")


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


PQ_KEX = {"X25519MLKEM768", "X25519Kyber768Draft00"}
CLASSIC_KEX = {"X25519", "P-256", "P-384", "P-521"}
TLS_LABELS = {"TLSv1.3", "TLSv1.2"}


def label(value, allowed):
    return value if isinstance(value, str) and value in allowed else "unexpected"


def owner_hosts():
    config = tomllib.loads((ROOT / "workers/api/wrangler.toml").read_text())
    hosts = {route["pattern"] for route in config.get("routes", [])}
    subdomain = os.environ.get("WORKERS_DEV_SUBDOMAIN", "")
    if re.fullmatch(r"[a-z0-9-]+", subdomain):
        hosts.add(f"{config['env']['staging']['name']}.{subdomain}.workers.dev")
    return hosts


def live(base_url, owner):
    parts = urllib.parse.urlsplit(base_url)
    host = parts.hostname or ""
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
    return False, f"PQC live: INCONCLUSIVE Worker fetch kex=unexpected tls={tls}"


def main():
    args = sys.argv[1:]
    if args[:1] == ["static"]:
        product = args[2] if args[1:2] == ["--guard-product"] and len(args) == 3 else None
        if len(args) != 1 and product != "sonari":
            raise SystemExit(__doc__)
        static()
        return
    if len(args) != 2 or args[0] != "live":
        raise SystemExit(__doc__)
    ok, message = live(args[1], os.environ.get("OWNER_API_KEY", ""))
    print(message)
    if not ok:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
