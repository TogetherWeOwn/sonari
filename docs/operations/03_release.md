# Release runbook

How Sonari ships. The whole flow lives in `.github/workflows/release.yml`; this page explains the parts a person has to know or set up once.

## Channels

| Channel | Trigger | What it produces |
| --- | --- | --- |
| nightly | Scheduled (`17 9 * * *`) or manual `nightly` | The Worker package of `main`, deployed to staging, smoke-tested and checked with the job contract on a disposable test site, then a prerelease tagged `vX.Y.Z-nightly.YYYYMMDD.N`. Only when `main` is at least 20 hours and one commit past the last nightly |
| stable | Manual `stable`, or push a `vX.Y.Z` tag | The staged package of the latest published nightly, promoted to production after the reviewed-SHA and key-policy guards, then a release tagged `vX.Y.Z`. Stable never ships a commit nightly has not staged |
| preview | Manual only | An untagged draft release for any branch. Nothing is deployed |

Set the repository variable `PAUSE_NIGHTLY=true` to stop scheduled nightlies. Manual runs still work.

Agents may start a release themselves (a manual `nightly`, `stable` or `preview` run of `release.yml`) whenever they are working toward a specific release; it needs no separate approval. The scheduled nightly stays daily at 09:17 UTC.

## How a version is decided

The version comes from the tag. The Worker reports its commit on `/health`, and the crates are not published, so no file carries the version and there is no finalize job: the tag is the version.

## One-time setup

1. Environments `staging`, `production` and `test-sites` hold the Worker secrets and the Cloudflare token (see the step `env` blocks in `release.yml` for the names). `production` admits only `main` and `v*` tags. The token is static, so no OIDC federation is needed.
2. Repository variables: `CREDENTIALS_KV_ID`, `WORKERS_DEV_SUBDOMAIN`, `PRODUCTION_HOSTNAME`, and `REVIEWED_DEPLOY_SHA` (below).
3. Optional: add `DISCORD_RELEASE_WEBHOOK_URL` for announcements.

## Cutting a stable release

1. Confirm the latest nightly is healthy: its staging deploy, smoke tests and job contract passed, and its prerelease is published.
2. Review the commit that nightly shipped and set the repository variable `REVIEWED_DEPLOY_SHA` to its full SHA. Production refuses any other commit.
3. If `KEY_POLICIES` changed, update `REVIEWED_KEY_POLICIES_SHA256` in the `production` environment first ([key rotation](./08_key-rotation.md)).
4. Run `gh workflow run release.yml --ref main -f channel=stable`. Without a `version` input, stable takes the version the latest nightly previewed.
5. Watch **Deploy to production**: it verifies the commit, downloads the package the nightly staged, checks the key-policy pin, deploys, smoke-tests `/health` (commit SHA), owner search, anonymous 401s and that the workers.dev address is off, and reads the effective key policies back.

## Recovering

- A failed deploy is never cancelled by a newer run. Fix the cause and re-run the failed jobs.
- A release stuck as a draft holds no tag. Delete it and start again.
- If the staged package has expired (artifact retention), run a manual `nightly` on the same commit first, then release.
