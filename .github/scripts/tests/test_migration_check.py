import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import migration_check


def diff(path, *lines):
    return f"+++ b/{path}\n@@ -0,0 +1 @@\n" + "".join(f"+{line}\n" for line in lines)


class MigrationCheckTest(unittest.TestCase):
    def test_flags_destructive_changes(self):
        for path, line in (
            ("workers/api/src/ledger.rs", 'sql.exec("ALTER TABLE jobs DROP COLUMN note")'),
            ("migrations/2.sql", "ALTER TABLE jobs RENAME TO runs;"),
            ("migrations/3.sql", "ALTER TABLE jobs ADD COLUMN size INTEGER NOT NULL;"),
            ("workers/api/wrangler.toml", 'deleted_classes = ["JobLedger"]'),
        ):
            self.assertEqual(len(migration_check.violations(diff(path, line))), 1, line)

    def test_allows_expand_steps_and_other_files(self):
        self.assertEqual(migration_check.violations(diff(
            "migrations/4.sql",
            "ALTER TABLE jobs ADD COLUMN size INTEGER NOT NULL DEFAULT 0;",
            "ALTER TABLE jobs ADD COLUMN note TEXT;",
        )), [])
        self.assertEqual(migration_check.violations(diff("docs/notes.md", "DROP TABLE jobs")), [])

    def test_marker_on_the_line_or_above_allows_a_reviewed_contract(self):
        self.assertEqual(migration_check.violations(diff(
            "migrations/5.sql", "-- rollback-safe: no code reads note since v12", "ALTER TABLE jobs DROP COLUMN note;",
        )), [])
        self.assertEqual(migration_check.violations(diff(
            "migrations/5.sql", "ALTER TABLE jobs DROP COLUMN note; -- rollback-safe: unused since v12",
        )), [])
        self.assertEqual(len(migration_check.violations(diff(
            "migrations/5.sql", "-- rollback-safe: ok", "SELECT 1;", "ALTER TABLE jobs DROP COLUMN note;",
        ))), 1)


if __name__ == "__main__":
    unittest.main()
