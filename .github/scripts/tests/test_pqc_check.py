import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import pqc_check


class PqcStaticTest(unittest.TestCase):
    @patch.dict(os.environ, {"GIT_DIR": "/foreign/.git", "GIT_WORK_TREE": "/foreign"})
    @patch.object(pqc_check.subprocess, "check_output")
    def test_scans_own_checkout(self, read):
        read.side_effect = [b"Cargo.lock\0kit/dockerfiles/index.md\0", b""]
        pqc_check.static()
        self.assertEqual(read.call_count, 2)
        for call in read.call_args_list:
            self.assertEqual(call.kwargs["cwd"], pqc_check.ROOT)
            self.assertNotIn("GIT_DIR", call.kwargs["env"])
            self.assertNotIn("GIT_WORK_TREE", call.kwargs["env"])

    @patch.object(pqc_check.subprocess, "check_output")
    def test_only_executable_calls_are_refused(self, read):
        tree = b"Cargo.lock\0lib.rs\0"
        examples = (
            b"// ring::default_provider()\n",
            b"/* outer /* nested */ rustls_rustcrypto::provider() */",
            b'let s = "with_protocol_versions( //";',
            b'let s = r##"quote "# ring::default_provider()"##;',
            b'let s = "escaped \\" ring::default_provider()";',
        )
        for example in examples:
            with self.subTest(example=example):
                read.side_effect = [tree, b"", example]
                pqc_check.static()
                read.side_effect = [tree, b"", example + b"\nring /* note */ :: default_provider();"]
                with self.assertRaisesRegex(SystemExit, "direct TLS"):
                    pqc_check.static()

        for call in (
            b"fn build<'a>() { rustls_rustcrypto::provider(); }",
            b"let quote = '\"'; ring::r#default_provider();",
            b"with_protocol_versions /* note */ (&[&version::TLS12]);",
        ):
            with self.subTest(call=call), self.assertRaisesRegex(SystemExit, "direct TLS"):
                read.side_effect = [tree, b"", call]
                pqc_check.static()

    @patch.object(pqc_check.subprocess, "check_output")
    def test_incomplete_or_native_tree_is_refused(self, read):
        for tree in (
            [b""],
            [b"Cargo.lock"],
            [b"Cargo.lock\0kit/Dockerfile.dev\0", b""],
            [b"Cargo.lock\0kit/worker.Dockerfile\0", b""],
            [b"Cargo.lock\0kit/worker.Dockerfile.release\0", b""],
            [b"Cargo.lock\0kit/Dockerfile-release\0", b""],
            [b"Cargo.lock\0kit/worker_DOCKERFILE.release\0", b""],
            [b"Cargo.lock\0lib/Cargo.lock\0", b"", b'name = "rustls"'],
            [b"Cargo.lock\0lib.rs\0", b"", b"ring::default_provider()"],
            [b"Cargo.lock\0lib.rs\0", b"", b"rustls_rustcrypto::provider()"],
            [b"Cargo.lock\0lib.rs\0", b"", b"with_protocol_versions(&[&version::TLS12])"],
        ):
            with self.subTest(tree=tree), self.assertRaises(SystemExit):
                read.side_effect = tree
                pqc_check.static()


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
