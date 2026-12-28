# Release runbook

How Sonari ships. A merge to `main` changes nothing in production. A maintainer starts each production deploy by hand; the versions below only name commits on `main`, and a version may name a commit that is not live yet.

## Deploying

Start a deploy of the head of `main` once its `Check` is green. Give the commit a `production-` tag of its own, then run the workflow on that tag:

```sh
tag=production-$(date -u +%Y%m%d-%H%M%S)
gh api 'repos/{owner}/{repo}/git/refs' -f ref="refs/tags/$tag" -f sha="$(gh api 'repos/{owner}/{repo}/commits/main' --jq .sha)"
gh workflow run deploy-production.yml --ref "$tag"
```

The `production` environment admits only `production-*` tags. GitHub turns away a job from any branch, so an old run of `main` that GitHub starts late cannot put an earlier version live.

Nothing else starts `.github/workflows/deploy-production.yml`. It first runs `.github/scripts/release-gate.sh`, which stops the run when `main` has moved on or its `Check` has not passed. Tag the new head and start again then; a rerun keeps the old commit. After that it packages the Worker, checks the key-policy pin, deploys to production, smoke-tests it and reads the effective key policies back, then posts the `deploy / production` commit status. Deploys run one at a time and a running one is never cancelled. One more run can wait; a newer one replaces it. The job fails after 15 minutes.

There is no staging, no reviewed-SHA variable and no approval step. Required checks and reviews happen on the pull request. Watch errors after a deploy, then fix forward. To roll back, merge a revert and deploy it the same way. The same commands redeploy `main` after a secret or variable change.

To try a change on Cloudflare before merging, label the pull request `preview`. `deploy-preview.yml` deploys a disposable `workers.dev` site keyed `pr<number>` and updates it on every push; removing the label or closing the pull request deletes it (`preview-cleanup.yml`, with the daily sweep as the retry). See [development](00_development.md#test-sites).

## Rollback-safe migrations

The old code keeps running until the new version is live, so a state change must work for the code before and after it. Expand first (add a nullable column or a column with a default, a new table, a new Durable Object class), stop using the old shape in a later release, and only then contract. The `Migrations` job in `Check` rejects the destructive lines that `.github/scripts/migration_check.py` lists. A reviewed contract step carries a `rollback-safe: <why nothing reads it any more>` comment on the line or the line above.

## Oldest safe rollback for ended jobs

A `job-ended:<job id>` row in the job ledger means that a caller was told the job never runs again, and may have given its slot to other work. The ledger refuses to retry a job that has this row. No release writes the row yet.

Once a release that writes these rows has deployed, never roll back past the commit that added the check:

```sh
git log --reverse --format='%h %s' -S'job-ended:' -- workers/api/src/jobs/ledger.rs | head -1
```

An older build ignores the rows and `POST /v1/jobs/{id}/retry` reopens those jobs. Revert the release that writes the rows and keep this check. The check leaves the rows in place, so they still apply after a roll forward. Before any release writes a row, you can revert the check like any other change.

## Releases

`.github/workflows/release.yml` deploys nothing.

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | A prerelease tagged `vX.Y.Z-nightly.YYYYMMDD.N` on `main`. Only when `main` has commits since the last nightly and the gap in `.github/scripts/check-nightly-release.cjs` has passed |
| stable | Manual `stable`, or push a `vX.Y.Z` tag | A release tagged `vX.Y.Z` on the commit of the latest published nightly |
| preview | Manual only | An untagged draft release for any branch |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. The version comes from the tag; the Worker reports its commit on `/health`.

## One-time setup

1. Environments `production` and `test-sites` hold the Worker secrets and the Cloudflare token (see the step `env` blocks in `deploy-production.yml` and `deploy-preview.yml` for the names). `production` admits only the tag pattern `production-*`, no branch, and has no reviewers or wait timer. `test-sites` admits `main` and `refs/pull/*/merge`. The token is static, so no OIDC federation is needed.
2. Repository variables: `CREDENTIALS_KV_ID`, `WORKERS_DEV_SUBDOMAIN` and `PRODUCTION_HOSTNAME`.
3. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.
4. If `KEY_POLICIES` changes, update `REVIEWED_KEY_POLICIES_SHA256` in the `production` environment first ([key rotation](./08_key-rotation.md)); the deploy fails before uploading when they disagree.
