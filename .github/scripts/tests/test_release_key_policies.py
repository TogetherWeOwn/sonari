import hashlib
import json
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import release_key_policies as guard


OWNER = "owner-fixture-credential-0123456789"
HOST = "worker.example.test"


def settings(raw, approved=None):
    return {
        "KEY_POLICIES": raw,
        "REVIEWED_KEY_POLICIES_SHA256": hashlib.sha256(
            (raw if approved is None else approved).encode("utf-8")
        ).hexdigest(),
        "OWNER_API_KEY": OWNER,
        "PRODUCTION_HOSTNAME": HOST,
    }


class ReleaseKeyPoliciesTest(unittest.TestCase):
    def test_preflight_pins_exact_bytes_and_requires_an_explicit_empty_policy(self):
        for raw, approved in (("", ""), ("{}", '{"service":{}}'), ("{}\n", "{}")):
            with self.subTest(raw=raw, approved=approved), patch.dict(
                os.environ, settings(raw, approved), clear=True
            ):
                with self.assertRaisesRegex(SystemExit, "missing or differs"):
                    guard.main("preflight")
        for raw in ("{}", "{\r\n  \"café\": {}\r\n}"):
            with patch.dict(os.environ, settings(raw), clear=True), patch("builtins.print"):
                guard.main("preflight")

    def test_preflight_rejects_bad_json_even_when_pinned(self):
        for raw in ('{"fixture-value":', '[]', '{"duplicate":{},"duplicate":{}}',
                    '{"owner":{"max_jobs_in_flight":true}}',
                    '{"owner":{"key_sha256":"' + "a" * 64 + '"}}'):
            with self.subTest(raw=raw), patch.dict(os.environ, settings(raw), clear=True):
                with self.assertRaisesRegex(SystemExit, "settings are invalid") as error:
                    guard.main("preflight")
                self.assertNotIn("fixture-value", str(error.exception))

    def test_effective_principals_follow_worker_defaults_and_caps(self):
        reader = "reader-fixture"
        reader_label = "key-" + guard.key_hash(reader)[:16]
        policies = {
            "owner": {"scopes": [], "max_jobs_in_flight": 100},
            "active": {"key_sha256": "a" * 64, "scopes": ["download", "catalog"],
                       "max_jobs_in_flight": 100},
            "revoked": {"key_sha256": "b" * 64, "scopes": ["download"], "revoked": True},
            reader_label: {"scopes": ["catalog", "download"]},
        }
        expected = guard.expected_keys(policies, OWNER, json.dumps([reader, OWNER, reader]))
        self.assertEqual(expected, {
            "owner": (("catalog", "download"), 16, False),
            "active": (("catalog", "download"), 16, False),
            "revoked": (("download",), 1, True),
            reader_label: (("catalog",), 0, False),
        })
        for configured, effective in ((8, 8), (0, 0)):
            policies["active"]["max_jobs_in_flight"] = configured
            self.assertEqual(guard.expected_keys(policies, OWNER, "")["active"],
                             (("catalog", "download"), effective, False))
        policies["revoked"]["revoked"] = False
        self.assertEqual(guard.expected_keys(policies, OWNER, "")["active"], (("catalog",), 0, False))

    def test_readback_requires_exact_effective_principals(self):
        raw = json.dumps({"service": {"key_sha256": "a" * 64, "scopes": ["download"]}})
        owner_row = (("catalog", "download"), 1, False)
        service_row = (("download",), 1, False)
        with patch.dict(os.environ, settings(raw), clear=True), patch.object(guard, "readback") as probe:
            for other in (None, ((), 1, False), (("download",), 0, False), (("download",), 1, True)):
                probe.return_value = {"owner": owner_row}
                if other is not None:
                    probe.return_value["service"] = other
                with self.assertRaisesRegex(SystemExit, "differs from the reviewed policy"):
                    guard.main("readback")
            probe.return_value = {"owner": owner_row, "service": service_row, "extra": service_row}
            with self.assertRaisesRegex(SystemExit, "differs from the reviewed policy"):
                guard.main("readback")
            probe.return_value = {"owner": owner_row, "service": service_row}
            with patch("builtins.print"):
                guard.main("readback")
            probe.assert_called_with(HOST, OWNER)

    def test_https_probe_uses_only_the_owner_usage_endpoint_and_rejects_redirects(self):
        with patch.object(guard, "HTTPSConnection") as factory:
            connection = factory.return_value
            response = connection.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"keys":[{"label":"owner","scopes":["download","catalog"],"max_jobs_in_flight":1,"revoked":false}]}'
            self.assertEqual(guard.readback(HOST, OWNER), {"owner": (("catalog", "download"), 1, False)})
            factory.assert_called_once_with(HOST, timeout=15)
            connection.request.assert_called_once_with(
                "GET", "/v1/keys/usage", headers={"Authorization": "Bearer " + OWNER}
            )
            response.status = 302
            with self.assertRaises(ValueError):
                guard.readback(HOST, OWNER)
