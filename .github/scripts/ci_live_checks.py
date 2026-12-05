"""Decide whether a main push needs live staging and job contract checks."""

import subprocess
import sys


DEPENDENCY_PATHS = {
    "Cargo.lock",
    "Cargo.toml",
    "crates/core/Cargo.toml",
    "workers/api/Cargo.toml",
}
AUDIT_POLICY_PATHS = {".cargo/audit.toml", "deny.toml"}
LIVE_CHECK_SUPPORT_PATHS = {
    ".github/scripts/ci_live_checks.py",
    ".github/scripts/tests/test_ci_live_checks.py",
}
LAUNCH_ALERT_PATHS = {
    "ops/launch-alerts/check.py",
    "ops/launch-alerts/catalog-launch-alerts.service",
    "ops/launch-alerts/catalog-launch-alerts.timer",
    "docs/launch-alerts.md",
    ".github/scripts/tests/test_launch_alerts.py",
}
CI_WORKFLOW_PATHS = {
    ".github/dependabot.yml",
    ".github/workflows/ci.yml",
    ".github/scripts/ci_live_checks.py",
    ".github/scripts/release_key_policies.py",
    ".github/scripts/tests/test_ci_live_checks.py",
    ".github/scripts/tests/test_release_key_policies.py",
    "AGENTS.md",
}
FIXTURE_LOAD_PATHS = {
    ".github/scripts/load_test.py",
    ".github/scripts/tests/test_load_test.py",
    ".github/scripts/ci_live_checks.py",
    ".github/scripts/tests/test_ci_live_checks.py",
    "docs/load-test.md",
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
    # This host monitor reads Cloudflare telemetry. It never ships in the Worker.
    if changed and changed <= LAUNCH_ALERT_PATHS:
        return False

    # Reviewed fixture, dependency, audit and release workflow changes can opt
    # out on a single squash commit while retaining the offline checks.
    if ".github/workflows/ci.yml" in changed and changed <= CI_WORKFLOW_PATHS:
        prefix = "ci: "
    elif ".github/scripts/load_test.py" in changed and changed <= FIXTURE_LOAD_PATHS:
        prefix = "test: "
    elif (
        changed & LAUNCH_ALERT_PATHS
        and changed <= LAUNCH_ALERT_PATHS | LIVE_CHECK_SUPPORT_PATHS | {"AGENTS.md"}
    ):
        prefix = "feat(ops): "
    elif not changed.isdisjoint(DEPENDENCY_PATHS):
        prefix = "chore(deps): "
    elif (
        changed & AUDIT_POLICY_PATHS
        and changed <= AUDIT_POLICY_PATHS | LIVE_CHECK_SUPPORT_PATHS
    ):
        prefix = "chore(deps): "
    else:
        return True
    if git("rev-list", "--parents", "-n", "1", head).split() != [head, before]:
        return True
    subject = git("show", "-s", "--format=%s", head)
    return not (subject.startswith(prefix) and SKIP_MARKER in subject)


if __name__ == "__main__":
    print(str(needs_live_checks(*sys.argv[1:])).lower())
