import contextlib
import io
import json
from pathlib import Path
import sys
import time
import unittest
from unittest.mock import Mock, patch
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import job_contract as contract


class JobContractTests(unittest.TestCase):
    def test_rejects_bad_error_envelopes_and_undocumented_statuses(self):
        client = contract.Client("https://example.workers.dev")
        entry = {"statuses": [503], "retryable": True, "meaning": "Try again."}
        client.error_codes = {"upstream_unavailable": entry}
        valid = {"error": {
            "code": "upstream_unavailable", "message": entry["meaning"],
            "retryable": True, "request_id": "test-rid",
        }}
        for status, body, retry_after, failure in [
            (503, valid, "1", None),
            (503, valid, None, "invalid Retry-After"),
            (503, {"error": "upstream_unavailable", "request_id": "test-rid"}, "1", "invalid error envelope"),
            (503, {"error": {**valid["error"], "request_id": "unrelated"}}, "1", "invalid error envelope"),
            (503, {"error": {**valid["error"], "code": "unlisted"}}, "1", "undocumented error code"),
            (502, valid, "1", "undocumented error code"),
        ]:
            with self.subTest(status=status, failure=failure):
                response = Mock(status=status)
                response.read.return_value = json.dumps(body).encode()
                response.getheader.side_effect = {
                    "Content-Type": "application/json",
                    "Retry-After": retry_after,
                }.get
                if failure is None:
                    self.assertEqual(client.check_error("catalog", response, "GET", None, "test-rid"), valid)
                else:
                    with self.assertRaisesRegex(contract.ContractError, failure):
                        client.check_error("catalog", response, "GET", None, "test-rid")

    def test_checks_track_progress_against_status(self):
        def track(status, stage, done=None, total=None, **extra):
            return {"status": status, "stage": stage, "bytes_done": done, "bytes_total": total, **extra}

        for valid in [
            track("queued", "queued"),
            track("running", "downloading", 0),
            track("running", "downloading", 6_291_456, 31_000_000),
            track("running", "tagging", 31_000_000, 31_000_000),
            track("running", "copying", 31_000_000, 31_000_000),
            track("done", "done", 30_000_000, 30_000_000, bytes=30_000_000),
            track("failed", None),
        ]:
            with self.subTest(valid=valid):
                contract.check_progress(valid, "rid")
        for invalid in [
            {"status": "running"},
            track("queued", "downloading"),
            track("running", "queued", 0),
            track("running", "downloading", 9, 5),
            track("running", "tagging", 5, 9),
            track("running", "copying", 5, None),
            track("running", "downloading", None, None),
            track("done", "done", 5, 6, bytes=6),
            track("done", "done", 5, 5, bytes=6),
            track("failed", "queued"),
        ]:
            with self.subTest(invalid=invalid):
                with self.assertRaisesRegex(contract.ContractError, "track progress"):
                    contract.check_progress(invalid, "rid")

    def test_reads_isrc_and_upc_from_flac_metadata(self):
        def string(value):
            return len(value).to_bytes(4, "little") + value

        comments = (string(b"fixture") + (2).to_bytes(4, "little")
                    + string(f"ISRC={contract.ISRC}".encode()) + string(f"UPC={contract.UPC}".encode()))
        file = b"fLaC\x84" + len(comments).to_bytes(3, "big") + comments
        self.assertEqual(contract.flac_comments(io.BytesIO(file)), {
            "ISRC": {contract.ISRC}, "UPC": {contract.UPC},
        })
        with self.assertRaisesRegex(contract.ContractError, "truncated FLAC"):
            contract.flac_comments(io.BytesIO(file[:-1]))

    def test_rejects_foreign_file_host_before_sending_credentials(self):
        api = Mock(host="ts-job-api.example.workers.dev")
        key = "fixture-service-key"
        job = {
            "id": "00000000-0000-4000-8000-000000000001", "type": "track",
            "tracks": [{"file": "01-01.flac", "bytes": 1234, "format_id": 6}],
        }
        expires = int(time.time()) + 900
        signature = contract.link_signature(key, job["id"], "01-01.flac", expires)
        link = f"https://other.example/v1/jobs/{job['id']}/files/01-01.flac?expires={expires}&signature={signature}"
        api.request.return_value = ({
            "job": job["id"], "status": "done", "expires_at": expires,
            "files": [{"name": "01-01.flac", "content_type": "audio/flac", "bytes": 1234, "url": link}],
        }, "test-rid")
        with self.assertRaisesRegex(contract.ContractError, "creating service key and site"):
            contract.signed_file(api, key, "fixture-owner-key", job)
        api.request.assert_called_once()

    def test_expired_link_uses_a_valid_signature_and_a_past_timestamp(self):
        api = Mock(host="ts-job-api.example.workers.dev")
        key = "fixture-service-key"
        name = "01-01.flac"
        now = int(time.time())
        expires = now + 900
        job = {
            "id": "00000000-0000-4000-8000-000000000001", "type": "track", "upc": contract.UPC,
            "tracks": [{"file": name, "bytes": 1234, "format_id": 6, "isrc": contract.ISRC}],
        }
        signature = contract.link_signature(key, job["id"], name, expires)
        link = f"https://{api.host}/v1/jobs/{job['id']}/files/{name}?expires={expires}&signature={signature}"
        api.request.side_effect = [
            ({"job": job["id"], "status": "done", "expires_at": expires, "files": [
                {"name": name, "content_type": "audio/flac", "bytes": 1234, "url": link},
            ]}, "test-rid"),
            ({"UPC": {contract.UPC}, "ISRC": {contract.ISRC}}, "test-rid"),
            ({}, "test-rid"), ({}, "test-rid"), ({}, "test-rid"), ({}, "test-rid"),
        ]
        contract.signed_file(api, key, "fixture-owner-key", job)
        query = parse_qs(urlsplit(api.request.call_args.args[1]).query)
        expired = int(query["expires"][0])
        self.assertLess(expired, now)
        self.assertEqual(query["signature"], [contract.link_signature(key, job["id"], name, expired)])

    @patch.object(contract, "HTTPSConnection")
    def test_request_failure_does_not_log_credentials_or_file_link(self, connection):
        connection.return_value.request.side_effect = ValueError("a-secret signed-file-path")
        logs = io.StringIO()
        with contextlib.redirect_stdout(logs), self.assertRaises(contract.ContractError) as error:
            contract.Client("https://ts-job-api.example.workers.dev").request(
                "file fetch", "/signed-file-path", "a-secret", (200,),
            )
        self.assertNotIn("a-secret", logs.getvalue() + str(error.exception))
        self.assertNotIn("signed-file-path", logs.getvalue() + str(error.exception))
