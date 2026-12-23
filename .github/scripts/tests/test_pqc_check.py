import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import pqc_check


class PqcLiveTest(unittest.TestCase):
    @patch.dict(os.environ, {"WORKERS_DEV_SUBDOMAIN": "account"})
    @patch.object(pqc_check, "get_json")
    def test_owner_key_goes_only_to_this_workers_hosts(self, get_json):
        for url in ("https://attacker.example", "https://other-worker.account.workers.dev"):
            with self.subTest(url=url):
                self.assertFalse(pqc_check.live(url, "owner-key")[0])
        get_json.assert_not_called()

        host = next(host for host in pqc_check.owner_hosts() if not host.endswith(".workers.dev"))
        for kex in ("X25519", ["X25519"]):
            with self.subTest(kex=kex):
                get_json.reset_mock()
                get_json.return_value = (200, {"kex": kex, "tls": "owner-key"})
                ok, message = pqc_check.live(f"https://{host}", "owner-key")
                get_json.assert_called_once_with(host, "/v1/ops/tls", "owner-key")
                self.assertFalse(ok)
                self.assertNotIn("owner-key", message)


if __name__ == "__main__":
    unittest.main()
