"""Decide whether a main push needs live staging and job contract checks."""

import subprocess
import sys


DEPENDENCY_PATHS = {
    "Cargo.lock",
    "Cargo.toml",
    "crates/core/Cargo.toml",
    "workers/api/Cargo.toml",
}
SKIP_MARKER = "[skip live qobuz]"


def git(*args):
    return subprocess.check_output(["git", *args], text=True)


def needs_live_checks(before, head):
    if not before or before == "0" * 40:
        return True

    paths = git("diff", "--name-only", "--no-renames", "-z", before, head, "--")
    changed = set(paths.split("\0")[:-1])
    if changed and changed <= DEPENDENCY_PATHS:
        return False

    # A reviewed dependency PR may carry source adaptations for a new crate API.
    # Only honor the explicit marker on a single dependency squash commit.
    if changed.isdisjoint(DEPENDENCY_PATHS):
        return True
    if git("rev-list", "--parents", "-n", "1", head).split() != [head, before]:
        return True
    subject = git("show", "-s", "--format=%s", head)
    return not (subject.startswith("chore(deps): ") and SKIP_MARKER in subject)


if __name__ == "__main__":
    print(str(needs_live_checks(*sys.argv[1:])).lower())
