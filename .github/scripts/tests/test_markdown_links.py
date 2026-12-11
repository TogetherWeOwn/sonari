from pathlib import Path
import re
import subprocess
import unittest

ROOT = Path(__file__).resolve().parents[3]
LINK = re.compile(r"\[[^\]]*\]\(([^)\s]+)\)")
HEADING = re.compile(r"^#{1,6}\s+(.*?)\s*#*\s*$")
ANCHOR = re.compile(r"<a\s+(?:id|name)=\"([^\"]+)\"")


def slug(heading):
    return re.sub(r"[^\w\- ]", "", heading.strip().lower()).replace(" ", "-")


def prose(text):
    fenced = False
    for line in text.splitlines():
        if line.lstrip().startswith("```"):
            fenced = not fenced
        elif not fenced:
            yield re.sub(r"`[^`]*`", "", line)


def anchors(path):
    found, seen = set(ANCHOR.findall(path.read_text())), {}
    for line in prose(path.read_text()):
        if match := HEADING.match(line):
            base = slug(match.group(1))
            found.add(f"{base}-{seen[base]}" if base in seen else base)
            seen[base] = seen.get(base, 0) + 1
    return found


def broken_links(path):
    broken = []
    for line in prose(path.read_text()):
        for target in LINK.findall(line):
            if re.match(r"[a-z]+:", target):
                continue
            file, _, fragment = target.partition("#")
            resolved = (path.parent / file).resolve() if file else path
            if not resolved.exists():
                broken.append(f"{path.relative_to(ROOT)} -> {target}: no such file")
            elif fragment and resolved.suffix in (".md", ".mdc") and fragment not in anchors(resolved):
                broken.append(f"{path.relative_to(ROOT)} -> {target}: no such heading")
    return broken


class MarkdownLinksTest(unittest.TestCase):
    def test_relative_links_resolve(self):
        files = subprocess.run(["git", "-C", str(ROOT), "ls-files", "*.md", "*.mdc"],
                               capture_output=True, text=True, check=True).stdout.split()
        broken = [hit for name in files for hit in broken_links(ROOT / name)]
        self.assertEqual(broken, [], "fix or delete each link:\n" + "\n".join(broken))


if __name__ == "__main__":
    unittest.main()
