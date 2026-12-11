from pathlib import Path
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[3]
MAX_LINES = 4


def long_comments(path, text):
    found, run, start = [], 0, 0
    for number, line in enumerate(text.splitlines() + [""], 1):
        stripped = line.strip()
        if stripped.startswith("//") and not stripped.startswith("//!"):
            start = start if run else number
            run += 1
            continue
        if run > MAX_LINES:
            found.append(f"{path}:{start} is {run} lines")
        run = 0
    return found


class CommentLengthTest(unittest.TestCase):
    def test_rust_comments_stay_short(self):
        files = subprocess.run(
            ["git", "-C", str(ROOT), "ls-files", "crates/*.rs", "workers/*.rs"],
            capture_output=True, text=True, check=True,
        ).stdout.split()
        found = [hit for path in files for hit in long_comments(path, (ROOT / path).read_text())]
        self.assertEqual(found, [], f"a comment over {MAX_LINES} lines explains what the code should show; "
                                    "rename, extract or type it instead:\n" + "\n".join(found))


if __name__ == "__main__":
    unittest.main()
