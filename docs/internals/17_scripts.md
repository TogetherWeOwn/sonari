# Scripts

- `.github/scripts/*.py` are the deploy and test-site tools the release and test-site workflows run. Keep them on the Python standard library, give each change a unit test in `.github/scripts/tests`, and never print a secret value.
- `.github/scripts/*.cjs` are the blueprint's release and workflow-policy scripts; `node --test .github/scripts/*.test.cjs` covers them.
- `scripts/cost-readback.py` is an operator tool (see the [cost metrics runbook](../operations/06_cost-metrics.md)).
- `scripts/setup-worktree.sh` and `scripts/check-changed.sh` come from the blueprint.
