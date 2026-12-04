import contextlib
import io
from pathlib import Path
import sys
import time
import unittest
from unittest.mock import Mock, patch
from urllib.parse import parse_qs, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import job_contract as contract


class JobContractTests(unittest.TestCase):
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
            ({}, "test-rid"), ({}, "test-rid"), ({}, "test-rid"),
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
