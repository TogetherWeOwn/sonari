from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_live_checks


class LiveChecksTest(unittest.TestCase):
    def test_launch_alert_changes_skip_only_the_worker_live_checks(self):
        monitor = "ops/launch-alerts/check.py\0"
        with patch.object(ci_live_checks, "git", return_value=monitor):
            self.assertFalse(ci_live_checks.needs_live_checks("base", "head"))
        selector = ".github/scripts/ci_live_checks.py\0AGENTS.md\0"
        marker = "feat(ops): check launch thresholds [skip live qobuz]"
        for paths, parents, subject, expected in (
            (monitor + selector, "head base", marker, False),
            (monitor + selector, "head base", "feat(ops): check launch thresholds", True),
            (monitor + selector, "head base other", marker, True),
            (selector, "head base", marker, True),
            (monitor + selector + "workers/api/src/lib.rs\0", "head base", marker, True),
        ):
            with self.subTest(paths=paths, parents=parents, subject=subject):
                with patch.object(ci_live_checks, "git", side_effect=[paths, parents, subject]):
                    self.assertEqual(ci_live_checks.needs_live_checks("base", "head"), expected)

    def test_fixture_load_skip_requires_marker_and_fixture_only_files(self):
        paths = (
            ".github/scripts/load_test.py\0.github/scripts/tests/test_load_test.py\0"
            ".github/scripts/ci_live_checks.py\0.github/scripts/tests/test_ci_live_checks.py\0"
            "docs/load-test.md\0"
        )
        marker = "test: verify fixture load [skip live qobuz]"
        for changes, history, subject, expected in (
            (paths, "head base", marker, False),
            (paths, "head base", "test: verify fixture load", True),
            (paths, "head parent", marker, True),
            (paths + "workers/api/src/lib.rs\0", "head base", marker, True),
            (paths + ".github/scripts/deploy-worker.py\0", "head base", marker, True),
            ("docs/load-test.md\0", "head base", marker, True),
        ):
            with self.subTest(changes=changes, history=history, subject=subject):
                with patch.object(ci_live_checks, "git", side_effect=[changes, history, subject]):
                    self.assertEqual(ci_live_checks.needs_live_checks("base", "head"), expected)

    def test_dependency_files_skip_live_checks(self):
        for paths in ("Cargo.lock\0", "crates/core/Cargo.toml\0Cargo.lock\0"):
            with self.subTest(paths=paths), patch.object(ci_live_checks, "git", return_value=paths):
                self.assertFalse(ci_live_checks.needs_live_checks("base", "head"))

    def test_dependency_adaptations_need_explicit_marker_on_a_single_commit(self):
        paths = "Cargo.lock\0crates/core/src/jobs/signing.rs\0"
        marker = "chore(deps): update crypto [skip live qobuz]"
        for changes, history, subject, expected in (
            (paths, "head base", marker, False),
            (paths, "head base", "fix: change signing", True),
            (paths, "head parent", marker, True),
            (paths, "head base elsewhere", marker, True),
            ("crates/core/src/jobs/signing.rs\0", "head base", marker, True),
        ):
            with self.subTest(changes=changes, history=history, subject=subject):
                with patch.object(ci_live_checks, "git", side_effect=[changes, history, subject]):
                    self.assertEqual(ci_live_checks.needs_live_checks("base", "head"), expected)

    def test_release_workflow_skip_requires_marker_and_no_runtime_changes(self):
        paths = (
            ".github/workflows/ci.yml\0.github/scripts/ci_live_checks.py\0"
            ".github/scripts/release_key_policies.py\0"
            ".github/scripts/tests/test_release_key_policies.py\0AGENTS.md\0"
        )
        marker = "ci: pin reviewed release [skip live qobuz]"
        for changes, history, subject, expected in (
            (paths, "head base", marker, False),
            (paths + ".github/dependabot.yml\0", "head base", marker, False),
            (paths, "head base", "ci: pin reviewed release", True),
            (paths, "head parent", marker, True),
            (paths + "workers/api/src/lib.rs\0", "head base", marker, True),
            (paths + ".github/scripts/deploy-worker.py\0", "head base", marker, True),
        ):
            with self.subTest(changes=changes, history=history, subject=subject):
                with patch.object(ci_live_checks, "git", side_effect=[changes, history, subject]):
                    self.assertEqual(ci_live_checks.needs_live_checks("base", "head"), expected)

    def test_audit_policy_skip_requires_marker_and_no_runtime_changes(self):
        paths = (
            ".cargo/audit.toml\0deny.toml\0.github/scripts/ci_live_checks.py\0"
            ".github/scripts/tests/test_ci_live_checks.py\0"
        )
        marker = "chore(deps): define audit policy [skip live qobuz]"
        for changes, history, subject, expected in (
            (paths, "head base", marker, False),
            (paths, "head base", "chore(deps): define audit policy", True),
            (paths, "head parent", marker, True),
            (paths + "workers/api/src/lib.rs\0", "head base", marker, True),
            (".github/scripts/ci_live_checks.py\0", "head base", marker, True),
        ):
            with self.subTest(changes=changes, history=history, subject=subject):
                with patch.object(ci_live_checks, "git", side_effect=[changes, history, subject]):
                    self.assertEqual(ci_live_checks.needs_live_checks("base", "head"), expected)
