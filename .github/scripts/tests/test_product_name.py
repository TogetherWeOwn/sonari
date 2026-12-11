import tomllib
import unittest

from committed import ROOT, committed_files

WRANGLER = "workers/api/wrangler.toml"


class ProductNameTest(unittest.TestCase):
    def test_code_reads_the_name_from_app_name(self):
        with open(ROOT / WRANGLER, "rb") as config:
            name = tomllib.load(config)["vars"]["APP_NAME"].lower()
        found = []
        for path in committed_files():
            if not path.startswith(("crates/", "workers/")) or path == WRANGLER:
                continue
            data = (ROOT / path).read_bytes()
            if b"\0" in data:
                continue
            for number, line in enumerate(data.decode(errors="replace").splitlines(), 1):
                if name in line.lower():
                    found.append(f"{path}:{number}:{line}")
        self.assertEqual(found, [], f"read the product name from APP_NAME in {WRANGLER} instead:\n" + "\n".join(found))


if __name__ == "__main__":
    unittest.main()
