"""Verify the reviewed production key policy before and after deployment."""

from contextlib import closing
import hashlib
import hmac
from http.client import HTTPException, HTTPSConnection
import json
import os
import re
import sys


POLICY_FIELDS = {
    "key_sha256", "revoked", "scopes", "max_jobs_in_flight",
    "callback_urls", "callback_signing_key",
}
SCOPES = ("catalog", "download")
MAX_RESPONSE_BYTES = 1024 * 1024


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError
    return result


def parse_policy(raw):
    policies = json.loads(raw.decode("utf-8"), object_pairs_hook=unique_object)
    if not isinstance(policies, dict):
        raise ValueError
    for label, policy in policies.items():
        label_size = len(label.encode("utf-8"))
        if not isinstance(policy, dict) or policy.keys() - POLICY_FIELDS:
            raise ValueError
        key_hash = policy.get("key_sha256")
        scopes = policy.get("scopes")
        cap = policy.get("max_jobs_in_flight")
        urls = policy.get("callback_urls", [])
        signing_key = policy.get("callback_signing_key")
        if key_hash is not None and (
            not isinstance(key_hash, str) or not re.fullmatch(r"[a-fA-F0-9]{64}", key_hash)
            or label == "owner" or label.startswith("key-") or not 1 <= label_size <= 64
        ):
            raise ValueError
        if type(policy.get("revoked", False)) is not bool:
            raise ValueError
        if scopes is not None and (
            not isinstance(scopes, list) or any(scope not in SCOPES for scope in scopes)
        ):
            raise ValueError
        if cap is not None and (type(cap) is not int or not 0 <= cap <= 2**32 - 1):
            raise ValueError
        if not isinstance(urls, list) or not all(isinstance(url, str) for url in urls):
            raise ValueError
        if signing_key is not None and not isinstance(signing_key, str):
            raise ValueError
        for value in urls + ([signing_key] if signing_key is not None else []):
            value.encode("utf-8")
    return policies


def key_hash(key):
    return hashlib.sha256(key.encode("utf-8")).hexdigest()


def expected_keys(policies, owner, raw_readers):
    readers = raw_readers.strip()
    if readers.startswith("["):
        readers = json.loads(readers)
        if not all(isinstance(key, str) for key in readers):
            raise ValueError
    else:
        readers = [key.strip() for key in re.split(r"[,\n]", readers)]

    services = [
        (label, policy) for label, policy in sorted(policies.items())
        if policy.get("key_sha256") is not None
    ]
    download_services = sum(
        not policy.get("revoked", False) and "download" in (policy.get("scopes") or ())
        for _, policy in services
    )
    # Match the Worker's precedence and effective scopes, including revoked entries.
    owner_cap = policies.get("owner", {}).get("max_jobs_in_flight")
    expected = {"owner": (SCOPES, min(16, 1 if owner_cap is None else owner_cap), False)}
    seen = {key_hash(owner)}
    for label, policy in services:
        digest = policy["key_sha256"].lower()
        if digest in seen:
            continue
        seen.add(digest)
        scopes = policy.get("scopes")
        scopes = ("catalog",) if scopes is None else scopes
        scopes = tuple(sorted(scope for scope in scopes if scope != "download" or download_services <= 1))
        cap = policy.get("max_jobs_in_flight")
        cap = min(16, 1 if cap is None else cap) if "download" in scopes else 0
        expected[label] = (scopes, cap, policy.get("revoked", False))
    for key in readers:
        if not key:
            continue
        digest = key_hash(key)
        if digest in seen:
            continue
        seen.add(digest)
        label = "key-" + digest[:16]
        if label in expected:
            raise ValueError
        scopes = policies.get(label, {}).get("scopes")
        scopes = ("catalog",) if scopes is None else scopes
        expected[label] = (tuple(scope for scope in scopes if scope != "download"), 0, False)
    return expected


def readback(host, owner):
    with closing(HTTPSConnection(host, timeout=15)) as connection:
        connection.request("GET", "/v1/keys/usage", headers={"Authorization": "Bearer " + owner})
        response = connection.getresponse()
        if response.status != 200:
            raise ValueError
        body = response.read(MAX_RESPONSE_BYTES + 1)
    if len(body) > MAX_RESPONSE_BYTES:
        raise ValueError
    entries = json.loads(body, object_pairs_hook=unique_object)["keys"]
    actual = {}
    if not isinstance(entries, list):
        raise ValueError
    for entry in entries:
        label, scopes = entry["label"], entry["scopes"]
        cap, revoked = entry["max_jobs_in_flight"], entry["revoked"]
        if (not isinstance(label, str) or label in actual or not isinstance(scopes, list)
                or any(scope not in SCOPES for scope in scopes)
                or type(cap) is not int or type(revoked) is not bool):
            raise ValueError
        actual[label] = (tuple(sorted(scopes)), cap, revoked)
    return actual


def main(mode):
    raw = os.environb.get(b"KEY_POLICIES", b"")
    pin = os.environb.get(b"REVIEWED_KEY_POLICIES_SHA256", b"")
    if not raw or not re.fullmatch(rb"[a-f0-9]{64}", pin) or not hmac.compare_digest(
        hashlib.sha256(raw).hexdigest().encode("ascii"), pin
    ):
        raise SystemExit("::error::Production key policy is missing or differs from its reviewed pin.")

    owner = os.environ.get("OWNER_API_KEY", "")
    host = os.environ.get("PRODUCTION_HOSTNAME", "")
    try:
        if not re.fullmatch(r"[A-Za-z0-9_-]{32,256}", owner) or not re.fullmatch(
            r"(?:[a-z0-9-]+\.)+[a-z0-9-]+", host
        ):
            raise ValueError
        expected = expected_keys(parse_policy(raw), owner, os.environ.get("API_KEYS", ""))
    except (ValueError, RecursionError):
        raise SystemExit("::error::Production key policy or key-usage settings are invalid.") from None

    if mode == "readback":
        try:
            actual = readback(host, owner)
        except (OSError, HTTPException, ValueError, KeyError, TypeError, RecursionError):
            raise SystemExit("::error::Production key usage readback failed.") from None
        if actual != expected:
            raise SystemExit("::error::Production key usage differs from the reviewed policy.")
        print("Production key usage matches the reviewed policy.")
    elif mode == "preflight":
        print("Production key policy matches its reviewed pin.")
    else:
        raise SystemExit("Invalid production key policy check mode.")


if __name__ == "__main__":
    main(sys.argv[1])
