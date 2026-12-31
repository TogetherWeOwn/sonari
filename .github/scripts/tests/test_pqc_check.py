import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import pqc_check


def regular_tree(path):
    return b"100644 blob ab\tCargo.lock\0" + f"100644 blob cd\t{path}\0".encode()


class PqcStaticTest(unittest.TestCase):
    @patch.object(pqc_check.subprocess, "check_output")
    def test_refuses_linked_inputs_before_reading_contents(self, read):
        for path in ("nested/Cargo.lock", "src/lib.rs"):
            tree = regular_tree(path).replace(b"100644 blob cd", b"120000 blob cd")
            read.side_effect = [tree, b""]
            with self.subTest(path=path), self.assertRaisesRegex(SystemExit, "regular file"):
                pqc_check.static()

    @patch.object(pqc_check.subprocess, "check_output")
    def test_ignores_unrelated_symlink(self, read):
        read.side_effect = [regular_tree("notes").replace(b"100644 blob cd", b"120000 blob cd"), b""]
        pqc_check.static()
        self.assertEqual(read.call_args.args[0], ["git", "cat-file", "blob", "ab"])

    @patch.dict(os.environ, {"GIT_DIR": "/foreign/.git", "GIT_WORK_TREE": "/foreign"})
    @patch.object(pqc_check.subprocess, "check_output")
    def test_scans_own_checkout(self, read):
        read.side_effect = [regular_tree("kit/dockerfiles/index.md"), b""]
        pqc_check.static()
        self.assertEqual(read.call_count, 2)
        for call in read.call_args_list:
            self.assertEqual(call.kwargs["cwd"], pqc_check.ROOT)
            self.assertNotIn("GIT_DIR", call.kwargs["env"])
            self.assertNotIn("GIT_WORK_TREE", call.kwargs["env"])

    @patch.object(pqc_check.subprocess, "check_output")
    def test_only_executable_calls_are_refused(self, read):
        tree = regular_tree("lib.rs")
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
            [regular_tree("kit/Dockerfile.dev"), b""],
            [regular_tree("kit/worker.Dockerfile"), b""],
            [regular_tree("kit/worker.Dockerfile.release"), b""],
            [regular_tree("kit/Dockerfile-release"), b""],
            [regular_tree("kit/worker_DOCKERFILE.release"), b""],
            [regular_tree("lib/Cargo.lock"), b"", b'name = "rustls"'],
            [regular_tree("lib.rs"), b"", b"ring::default_provider()"],
            [regular_tree("lib.rs"), b"", b"rustls_rustcrypto::provider()"],
            [regular_tree("lib.rs"), b"", b"with_protocol_versions(&[&version::TLS12])"],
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
