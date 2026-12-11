from pathlib import Path
import subprocess
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[3]
WRANGLER = "workers/api/wrangler.toml"


class ProductNameTest(unittest.TestCase):
    def test_code_reads_the_name_from_app_name(self):
        with open(ROOT / WRANGLER, "rb") as config:
            name = tomllib.load(config)["vars"]["APP_NAME"]
        found = subprocess.run(
            ["git", "-C", str(ROOT), "grep", "-n", "-i", "-I", "-F", name, "--",
             "crates", "workers", f":!{WRANGLER}"],
            capture_output=True, text=True,
        ).stdout
        self.assertEqual(found, "", f"read the product name from APP_NAME in {WRANGLER} instead:\n{found}")


if __name__ == "__main__":
    unittest.main()
