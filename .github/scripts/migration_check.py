"""Fail a change whose database or Durable Object migration is not rollback-safe.

Production deploys on every merge, so a migration must work for the code before and after
it (expand/contract): add first, stop using the old shape in a later release, drop last.
The check reads only the lines a change adds. A destructive line needs a
`rollback-safe: <reason>` comment on it or on the line above, which a reviewer reads.
"""

import re
import subprocess
import sys

RULES = (
    (re.compile(r"\bDROP\s+(TABLE|COLUMN)\b", re.I), "drops a table or column"),
    (re.compile(r"\bRENAME\s+(TO|COLUMN)\b", re.I), "renames a table or column"),
    (re.compile(r"\bADD\s+COLUMN\b(?=.*\bNOT\s+NULL\b)(?!.*\bDEFAULT\b)", re.I),
     "adds a NOT NULL column without a default"),
    (re.compile(r"^\s*(deleted_classes|renamed_classes|transferred_classes)\s*="),
     "deletes, renames or transfers a Durable Object class"),
)
SOURCE = re.compile(r"(\.sql|\.rs|(^|/)wrangler\.toml)$")
MARKER = "rollback-safe:"


def violations(diff):
    found, path, previous = [], None, ""
    for line in diff.splitlines():
        if line.startswith("+++ "):
            path = line[6:] if line.startswith("+++ b/") else None
            previous = ""
        elif path and SOURCE.search(path) and line.startswith("+") and not line.startswith("+++"):
            added = line[1:]
            if MARKER not in added and MARKER not in previous:
                found += [f"{path}: {why}: {added.strip()}" for rule, why in RULES if rule.search(added)]
            previous = added
        else:
            previous = ""
    return found


def main(base="HEAD^1"):
    diff = subprocess.run(
        ["git", "diff", "--unified=0", "--no-ext-diff", "--no-renames", base, "HEAD"],
        capture_output=True, text=True, check=True,
    ).stdout
    found = violations(diff)
    for item in found:
        print(f"::error::{item}")
    if found:
        raise SystemExit(
            "Migration is not rollback-safe. Expand first, stop using the old shape in a later "
            "release, then contract; or mark a reviewed contract step with `rollback-safe: <reason>`."
        )
    print("Migrations are rollback-safe.")


if __name__ == "__main__":
    main(*sys.argv[1:])
