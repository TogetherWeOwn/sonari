import tomllib
import unittest

from committed import ROOT, committed_files


def toml(path):
    return tomllib.loads((ROOT / path).read_text())


def scripts():
    paths = [path for path in committed_files() if path.endswith(".py") and "/tests/" not in path]
    return [(path, (ROOT / path).read_text()) for path in paths]


class WorkspacePolicyTest(unittest.TestCase):
    def test_every_crate_applies_the_workspace_lints(self):
        for member in toml("Cargo.toml")["workspace"]["members"]:
            with self.subTest(member=member):
                self.assertEqual(toml(f"{member}/Cargo.toml").get("lints"), {"workspace": True})

    def test_every_supply_chain_exception_says_why(self):
        deny = toml("deny.toml")
        exceptions = [
            *deny.get("advisories", {}).get("ignore", []),
            *deny.get("bans", {}).get("skip", []),
            *deny.get("bans", {}).get("skip-tree", []),
            *deny.get("licenses", {}).get("exceptions", []),
        ]
        for entry in exceptions:
            with self.subTest(entry=entry):
                self.assertTrue(isinstance(entry, dict) and str(entry.get("reason", "")).strip())

    def test_no_script_lets_a_token_follow_a_redirect(self):
        for path, text in scripts():
            if "Authorization" in text:
                with self.subTest(script=path):
                    self.assertFalse("urlopen(" in text, (
                        "urlopen resends Authorization to the host a redirect names. "
                        "Use http.client.HTTPSConnection, which follows no redirect."
                    ))

    def test_every_script_limits_the_reply_it_reads(self):
        for path, text in scripts():
            for unlimited in (".read()", "json.load("):
                with self.subTest(script=path):
                    self.assertFalse(unlimited in text, f"{unlimited} has no limit. Use read(MAX_RESPONSE_BYTES).")


if __name__ == "__main__":
    unittest.main()
