from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[3]


def toml(path):
    return tomllib.loads((ROOT / path).read_text())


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


if __name__ == "__main__":
    unittest.main()
