# Engineering Guidelines

## Production facts

> Ground truth for measuring, optimizing or changing infra in this repo. Read this before any climb, cost/perf work or deploy change. Each fact cites the file and line on `main` it comes from; `t3-prodfacts` (server, hourly + before every climb/codepass) fails when a cited snippet no longer matches. If you change a cited config, update the fact in the same PR.

- **Hosting/runtime:** one Rust Cloudflare Worker (workers-rs, wasm32) built with worker-build. [`workers/api/wrangler.toml:2`] `main = "build/index.js"` [`workers/api/wrangler.toml:30`] `command = "worker-build --release"`
- **No containers, no SQL database yet:** pure Workers only (job state lives in a Durable Object, not D1). [`workers/api/wrangler.toml`] !`containers` [`workers/api/wrangler.toml`] !`d1_databases`
- **Branding:** the product name lives only in the APP_NAME var. [`workers/api/wrangler.toml:26`] `APP_NAME = "Sonari"`
- **Environments:** production and staging are separate Worker scripts with separate credential KV namespaces. Production answers only on the Workers Custom Domain `catalog-api.pyr8zdl.com` (a subdomain of the owner's existing zone); its workers.dev address is off. Staging stays on workers.dev. Preview URLs are off. Only `/health` answers without a key; every other path, including unknown ones, returns 401/403. [`workers/api/wrangler.toml:5`] `workers_dev = false` [`workers/api/wrangler.toml:6`] `preview_urls = false` [`workers/api/wrangler.toml:7`] `custom_domain = true` [`workers/api/wrangler.toml:86`] `[env.staging]` [`workers/api/wrangler.toml:88`] `workers_dev = true`
- **Outbound routing:** All environments use public fetch routing so allowlisted job callbacks can reach Workers on the same zone. [`workers/api/wrangler.toml:4`] `compatibility_flags = ["global_fetch_strictly_public"]`
- **Observability:** Workers Logs retain structured request records at full sampling for request ID lookup. Traces sample 5% of invocations. Cloudflare redacts query strings from telemetry URLs, and invocation logs are off to protect signed file links. [`workers/api/wrangler.toml:10`] `enabled = true` [`workers/api/wrangler.toml:11`] `head_sampling_rate = 1` [`workers/api/wrangler.toml:12`] `redact_query_string = true` [`workers/api/wrangler.toml:18`] `invocation_logs = false` [`workers/api/wrangler.toml:21`] `[observability.traces]` [`workers/api/wrangler.toml:22`] `enabled = true` [`workers/api/wrangler.toml:23`] `head_sampling_rate = 0.05`
- **Daily cost:** the 01:00 UTC run of the hourly cron reports prior-day route activity and sampled Workers CPU, with an R2 inventory snapshot and daily operation counts. The R2 entry also carries `retained_bytes` (the `audio/` prefix), `retained_growth_bytes` against the previous day's snapshot and `days_to_8gb` at that growth; growth stays null until a previous snapshot exists, and days stays null while the bytes are not growing, except that days is 0 once 8 GB is reached. Reports are written to Workers Logs and Analytics Engine. Each finished track delivery logs its wall time and per-phase times (`wall_ms`, `phase_ms`) and writes one Analytics Engine point to the same dataset with `job_phases` in blob 1, which the daily readback never selects. [`workers/api/wrangler.toml:150`] `binding = "COST_DAILY"` [`workers/api/wrangler.toml:151`] `dataset = "catalog_api_cost_daily"`
- **Credential refresh and smoke canary:** the production Worker checks the player bundle version hourly and stores credentials in KV. Dedicated instances of the existing ledger serialize bundle and session refreshes across isolates and share their results while KV propagates. A separate 15-minute trigger checks the Worker and synthetic catalog, job and R2 fixtures and reports to Workers Logs. [`workers/api/wrangler.toml:36`] `binding = "CREDENTIALS"` [`workers/api/wrangler.toml:84`] `crons = ["0 * * * *", "7,22,37,52 * * * *"]`
- **Rate limit:** 60 catalog requests per key per minute at each Cloudflare location. Each Worker environment also shares a ledger-backed upstream pace of one request per 350 ms across its keys and isolates. [`workers/api/wrangler.toml:41`] `simple = { limit = 60, period = 60 }`
- **API key registry:** authenticated requests consult a separate SQLite-backed instance of the ledger class for immediate revocation. Last-used timestamps are written at most once per minute per key. A replacement key that is still absent from deployment settings also uses a per-IP lookup budget. [`workers/api/src/keys/registry.rs:18`] `const LAST_USED_INTERVAL_MS: u64 = 60_000;` [`workers/api/src/keys/registry.rs:561`] `id_from_name("credential-registry")` [`workers/api/src/lib.rs:358`] `credential-probe:{ip}`
- **Download jobs:** jobs run on a Queue (one message per track, one consumer at a time) with a dead-letter queue for transport failures. A second copy queue (up to 3 consumers, batches of up to 8, same dead-letter queue) receives each track and cover/booklet message first: a track already retained in R2 is copied there without waiting for a transfer or taking an account transfer slot, and any other track is handed on to the transfer queue. [`workers/api/wrangler.toml:69`] `max_batch_size = 8` [`workers/api/wrangler.toml:72`] `max_concurrency = 3` It runs the messages of a batch together, so a job of retained tracks copies them in parallel instead of one after another. The job ledger tracks copy leases per track outside the account cap and transfer spacing. The ledger is one SQLite-backed Durable Object that holds job state, per-key job caps, daily key-usage counters and the account-wide transfer cap (`QOBUZ_MAX_CONCURRENCY`, default 1, clamped to 2). The ledger spaces transfer starts by at least 2 seconds. Tagged files go to a private R2 bucket under `jobs/<job>/`; the deploy script creates the bucket and queues, sets lifecycle rules (tmp 1 d, cache 7 d, jobs 30 d, stale multipart uploads 1 d) and fails if the bucket has r2.dev or custom-domain access. The private `audio/v1/` prefix retains one reusable object per track and requested quality indefinitely so future jobs can use the completed audio. Jobs can refresh its tags from R2. The daily inventory reports retained audio bytes separately from the 30-day job copies. Consumers may use up to 5 minutes of CPU. [`workers/api/wrangler.toml:27`] `QOBUZ_MAX_CONCURRENCY = "1"` [`workers/api/wrangler.toml:33`] `cpu_ms = 300000` [`workers/api/wrangler.toml:47`] `bucket_name = "catalog-api-downloads"` [`workers/api/wrangler.toml:58`] `max_concurrency = 1` [`workers/api/wrangler.toml:59`] `dead_letter_queue = "catalog-api-jobs-dead"` [`workers/api/wrangler.toml:81`] `new_sqlite_classes = ["JobLedger"]`
- **Deploy path:** CI runs fmt, Clippy, tests and the wasm32 build on code PRs and main pushes. Documentation-only PRs complete the required Rust check without a build. On PRs, cargo-deny checks Rust advisories, bans, licenses and sources, and the audio conformance test runs when its inputs change. Main pushes queue for their own Worker package build, staging deploy, catalog and auth smoke tests, and job-contract check on a disposable test site. Cargo manifest and lockfile-only pushes and operations-host launch monitor-only pushes skip live checks. A reviewed launch monitor squash that also updates the live-check selector, its tests or this file must include `[skip live qobuz]` in its `feat(ops):` title. A reviewed dependency squash commit with API adaptations or a CI workflow-only squash (including Dependabot configuration) may also skip live checks by including `[skip live qobuz]` in its `chore(deps):` or `ci:` title, respectively. Use the `stage_only` dispatch on main to stage and run live checks for an exact commit before release. The protected production dispatch runs on main and uses the artifact and deployment scripts from the full reviewed SHA in main history after release approval and a successful staging run. It smoke-tests `/health` (commit SHA), owner search, anonymous 401s and that its workers.dev address is off. Both stages also report, without gating, the Worker fetch key exchange (`/v1/ops/tls`, `.github/scripts/pqc_check.py`). [`.github/workflows/ci.yml:6`] `branches: [main]` [`.github/workflows/ci.yml:28`] `queue: max` [`.github/workflows/ci.yml:185`] `name: Stage and smoke-test Worker` [`.github/workflows/ci.yml:222`] `name: Verify the job contract on a test site` [`.github/workflows/ci.yml:261`] `name: Deploy reviewed Worker to production`

## What this project is
A private Rust Worker API over a music store's catalog: search, album/track/artist/playlist/label/genre metadata with normalised credits, ISRC/UPC, quality info and cover URLs. Later rows add the owner's personal download side (signed file URLs, tagged downloads, R2 album jobs). Design and rows: `/home/ubuntu/t3-handoff/progress/sonari.design.md` and `progress/sonari.queue.md`.

## Rules
- **Rename-proof:** never hardcode the product name in crate names, identifiers, code, payloads or tests; read it from `APP_NAME`. Deployment identifiers stay in wrangler config only.
- **Clean implementation:** never reference or copy third-party downloader projects or their code in code, comments, docs, commits or PRs.
- **Standalone:** no code, bindings or databases shared with any other project. Other projects may only ever call it as ordinary API clients.
- **Download access:** download endpoints answer only the owner key and reviewed service keys listed in `KEY_POLICIES` with the `download` scope. A service key's callers may include its operator's customers (owner decision 2026-12-05). There is still no public, shareable or anonymous access. Sonari stays a generic API with no code, names or routes specific to any caller.
- **Never commit secrets** (app secrets, user tokens, API keys, account credentials). They live in Worker secrets / KV only.
- **No README.md.**
- Deterministic first: credential refresh is a regex scrape, never an AI call.

## Engineering discipline
- Follow `/home/ubuntu/t3-handoff/T3-WORKING-MODEL.md` for task execution, reviews and the release gate.
- Run `bash scripts/setup.sh` once per clone to install the required pre-push hook. Linked worktrees share the installation. Rerun setup after changes to `scripts/prepush.sh`.
- Commit first, then run `scripts/prepush.sh` before pushing. Push only when it passes. The hook checks the outgoing Git refs and scans text added by their commits with redacted Gitleaks output.
- For Rust changes the check runs workspace format and Clippy (host and wasm32), package tests for the changed crates and their dependents, and the release Worker build. It checks the CI package files and the 10 MiB compressed Workers Paid upload limit. Deployment script changes run their local unit tests. Budget about three minutes with a warm Cargo cache.
- Install Gitleaks 8.30.1 or later, Node.js, Python 3, and the CI Rust tools with `rustup toolchain install stable --profile minimal --component rustfmt,clippy --target wasm32-unknown-unknown` and `cargo +stable install worker-build --version 0.9.0 --locked`. Keep PR checks lean by cancelling superseded runs.

## Production key policy

Set `REVIEWED_KEY_POLICIES_SHA256` as a secret in the `production` environment to the lowercase SHA-256 of the exact UTF-8 bytes delivered to the runner as `KEY_POLICIES`. The guard hashes those bytes as supplied. `gh secret set` with redirected stdin removes trailing CR and LF bytes before storing the value. Preserve every other byte when computing the pin. An intentional revocation with `{}` also requires a matching pin.

The production workflow checks the pin before running deployment code. After deployment, it uses the owner-only `/v1/keys/usage` endpoint to check the effective principals, scopes, job caps and revocation state.

## Test sites

Dispatch `test-site-sweep.yml` on `main` with the full PR head SHA as `sha` and a
`key` such as `pr42` or a lowercase alphanumeric row slug. The run packages the
PR checkout without secrets and uses the deployment scripts from `main`. It
reports the site URL, deployed commit, and smoke results. Use the staging owner
key for requests. Each site permits one queued job transfer at a time. Sites
share the upstream account, so queued transfers can overlap across sites.

Run the job contract against a fresh site dedicated to the check with
`python3 .github/scripts/deploy-worker.py test-site-contract <key>`. Supply the
same `TEST_SITE_SHA`, `WORKERS_DEV_SUBDOMAIN`, `OWNER_API_KEY`, and Cloudflare
account and token as the site deploy. The check installs and revokes its own
service key and prints request IDs. Main CI deploys and deletes its own site
for each attempt, and production requires the successful main run.

After recording proof, dispatch the same workflow with the same `key` and
`delete=true`. Check that it reports zero remaining resources. The daily
sweep removes abandoned sites after 24 hours, or sooner if their keyed PR
closes or disappears. A dispatch with no inputs inventories test resources
and lists Worker secret names. Use `apply=true` to run a live sweep after the
dry run. If a test Worker has a custom domain or route, the sweep stops before
making changes. Resolve the routing violation before retrying.

The `test-sites` Actions environment accepts deployments from `main`. It holds
the staging Worker secret values and an account token for Workers Scripts,
Workers KV Storage, Workers R2 Storage, Queues, and Account Settings Read.
