# Sonari

Sonari is a private Rust API over a music store's catalog, running as one Cloudflare Worker (workers-rs, wasm32). It serves search and album, track, artist, playlist, label and genre metadata with normalised credits, ISRC/UPC, quality info and cover URLs, plus the owner's download side: signed file URLs, tagged downloads and R2 album jobs. Pure logic lives in `crates/core` (no I/O, unit-tested on the host); the Worker in `workers/api` wires it to Cloudflare (KV, R2, Queues, a Durable Object ledger and Analytics Engine).

## What makes Sonari special?

- **Keys and files stay private.** Keys, account credentials and signed file links never reach a log, a commit or a caller that does not own them.
- **The contract is the promise.** `openapi.json` matches the routes, and every error has a stable `error.code` callers can branch on.
- **Generic and standalone.** Sonari serves any caller the same way through its key and scopes; no caller gets its own code, names or routes.
- **Cheap to run.** Each key has a cap, and a cost improvement that is worth doing is done now, even when today's saving is small.
- **Measured.** Every response carries a request ID, usage is counted per key, and a daily cost record shows what the service costs.

## A note from Ricky

I like ambitious ideas, simple systems, and software that feels obvious. Do not preserve complexity just because it already exists. Do not introduce machinery because it looks architecturally impressive. Understand the real constraint, then fight for the smallest model that makes the correct behavior unsurprising.

Channel both "measure twice, cut once" and "yagni". Fight scope creep. Try to honor the dev's intent in both a minimal and realistic fashion.

The rest of this document is meant to help you navigate the codebase and make changes effectively. Think of these instructions less as "hard rules", more as "good defaults". The developer's preferences should be able to override anything here.

Of note: Most Sonari changes come from AI agents running in T3 Code on a shared machine that also runs other projects' dev servers and agents. Be careful with processes, ports and data that are not yours. When you find a problem, fix its cause instead of working around it, and write code the next agent can read and change safely.

## Terminology

Say owner for the holder of the owner key, caller for any client using a service key, and we, us or maintainers for Ricky and the agents building Sonari.
- Domain terms (owner key, service key, scope, ledger, job, transfer, retained audio, test site): [00_glossary.md](docs/internals/00_glossary.md).

## The ways to hurt yourself

1. **Killing by pattern.** Never `pkill -f`, `pgrep | kill`, or `kill` a PID you found by matching a name, path, or worktree string. Your own agent process has this worktree's path in its argv, and this machine runs several other dev servers at once. Kill only a PID you captured at spawn, or the owner of your port from `ss -H -ltnp` after confirming `/proc/<pid>/cwd` is your worktree.
1. **Committing a secret.** App secrets, user tokens, API keys and account credentials live in Worker secrets, KV and GitHub environment secrets only. Never commit one, never echo one in a log, PR or comment. Signed file links count: invocation logs are off and query strings are redacted for that reason.
1. **Hardcoding the product name.** Sonari must stay rename-proof: never put the product name in crate names, identifiers, code, payloads or tests. Read it from `APP_NAME`; deployment identifiers stay in `workers/api/wrangler.toml`.
1. **Copying a downloader.** Never reference or copy third-party downloader projects or their code, in code, comments, docs, commits or PRs. This is a clean implementation.
1. **Coupling to another project.** Sonari is standalone: no code, bindings or databases shared with any other project. Other projects only ever call it as ordinary API clients, and it carries no code, names or routes specific to any caller.
1. **Widening download access.** Download endpoints answer only the owner key and reviewed service keys listed in `KEY_POLICIES` with the `download` scope. There is no public, shareable or anonymous access.
1. **Reaching for a model.** Deterministic first: credential refresh is a regex scrape, never an AI call.

## Hit every surface

The most common defect in this repo is a change that works on the path you tested and is missing everywhere else. Before calling API work done, walk this list and say which entries applied:

- **API contract.** A route, parameter, response field or error code change updates `workers/api/openapi.json` (the drift test fails otherwise) and the TypeScript contracts in `workers/api/*-contract.ts` when a job or match shape changes.
- **Scopes and keys.** A new endpoint names its scope, and download access stays limited to the `download` scope.
- **Deploy and test sites.** A new binding, queue, bucket or secret lands in `workers/api/wrangler.toml` (both environments), `.github/scripts/deploy-worker.py`, the step env of `deploy-production.yml` and `deploy-preview.yml`, and the test-site sweep.
- **Cost.** A new upstream call or R2 operation shows up in the daily cost report fields.
- **Docs.** Check whether the change makes existing guidance inaccurate. Follow [Documentation](#documentation).

## Production facts

Ground truth for measuring, optimizing or changing infra here. Each fact cites a file and line on `main`; `t3-prodfacts` fails when a cited snippet no longer matches, so update the fact in the same PR that changes the cited config.

- **Runtime:** one Rust Cloudflare Worker (workers-rs, wasm32) built with worker-build; pure Workers, no containers, no D1. [`workers/api/wrangler.toml:2`] `main = "build/index.js"` [`workers/api/wrangler.toml:30`] `command = "worker-build --release"` [`workers/api/wrangler.toml`] !`containers` [`workers/api/wrangler.toml`] !`d1_databases`
- **Branding:** the product name lives only in the `APP_NAME` var. [`workers/api/wrangler.toml:26`] `APP_NAME = "Sonari"`
- **Environments:** production answers only on its Workers Custom Domain (workers.dev and preview URLs are off); staging is a separate Worker script on workers.dev. [`workers/api/wrangler.toml:5`] `workers_dev = false` [`workers/api/wrangler.toml:6`] `preview_urls = false` [`workers/api/wrangler.toml:7`] `custom_domain = true` [`workers/api/wrangler.toml:113`] `[env.staging]` [`workers/api/wrangler.toml:115`] `workers_dev = true`
- **Outbound routing:** public fetch routing only, so allowlisted job callbacks can reach Workers on the same zone. [`workers/api/wrangler.toml:4`] `compatibility_flags = ["global_fetch_strictly_public"]`
- **Observability:** structured request logs at full sampling for request-ID lookup, traces at 5%, query strings redacted, invocation logs off because file links carry their signature in the query. [`workers/api/wrangler.toml:11`] `head_sampling_rate = 1` [`workers/api/wrangler.toml:12`] `redact_query_string = true` [`workers/api/wrangler.toml:18`] `invocation_logs = false` [`workers/api/wrangler.toml:23`] `head_sampling_rate = 0.05`
- **Cron:** the hourly trigger sweeps jobs, refreshes the session and credentials, and at 01:00 UTC writes the prior day's cost report to Workers Logs and Analytics Engine; a 15-minute trigger runs the smoke canary. [`workers/api/wrangler.toml:111`] `crons = ["0 * * * *", "7,22,37,52 * * * *"]` [`workers/api/wrangler.toml:202`] `dataset = "catalog_api_cost_daily"` [`workers/api/src/cost/report.rs:71`] `/// Run at 01:00 UTC`
- **Rate limit:** 60 requests per key per minute at each Cloudflare location, plus one upstream request per 350 ms across keys and isolates per environment. [`workers/api/wrangler.toml:41`] `simple = { limit = 60, period = 60 }` [`workers/api/src/upstream.rs:11`] `const INTERVAL_MS: u64 = 350;`
- **API key registry:** one Durable Object instance of the ledger class checks keys for immediate revocation; last-used timestamps are written at most once a minute per key. [`workers/api/src/keys/registry.rs:18`] `const LAST_USED_INTERVAL_MS: u64 = 60_000;` [`workers/api/src/keys/registry.rs:561`] `id_from_name("credential-registry")`
- **Download jobs:** the private R2 bucket `DOWNLOADS` holds tagged files and retained audio (`audio/v1/<id>/<quality>`, kept indefinitely for reuse). Work flows through queues sharing one dead-letter queue: copy (up to 3 consumers, batches of 8) for tracks already in R2, transfer (one consumer) for the rest, and two live lanes (one consumer each). The `JobLedger` Durable Object (SQLite) holds job state, per-key caps and the account transfer cap `QOBUZ_MAX_CONCURRENCY` (default 1, clamped to 2); it starts transfers at least 2 s apart and lets live tracks use two extra slots. Worker invocations, queue consumers included, may use up to 5 minutes of CPU. [`workers/api/wrangler.toml:27`] `QOBUZ_MAX_CONCURRENCY = "1"` [`workers/api/wrangler.toml:33`] `cpu_ms = 300000` [`workers/api/wrangler.toml:47`] `bucket_name = "catalog-api-downloads"` [`workers/api/wrangler.toml:59`] `dead_letter_queue = "catalog-api-jobs-dead"` [`workers/api/wrangler.toml:69`] `max_batch_size = 8` [`workers/api/wrangler.toml:72`] `max_concurrency = 3` [`workers/api/wrangler.toml:80`] `queue = "catalog-api-jobs-live"` [`workers/api/wrangler.toml:92`] `queue = "catalog-api-jobs-live-2"` [`workers/api/wrangler.toml:108`] `new_sqlite_classes = ["JobLedger"]` [`workers/api/src/upstream.rs:26`] `.clamp(1, 2)` [`crates/core/src/jobs/ledger.rs:14`] `const TRANSFER_INTERVAL_MS: u64 = 2_000;` [`crates/core/src/jobs/ledger.rs:19`] `const LIVE_TRANSFERS: usize = 2;` [`crates/core/src/jobs/ledger.rs:40`] `audio/v1/{id}/{quality}`
- **Deploy path:** every push to `main` runs `deploy-production.yml` (one deploy at a time, never cancelled); there is no staging step or approval. A PR labeled `preview` gets a disposable `pr<number>` site on workers.dev. [`.github/workflows/deploy-production.yml:10`] `- main` [`.github/workflows/deploy-production.yml:19`] `group: sonari-production` [`.github/workflows/deploy-production.yml:20`] `cancel-in-progress: false` [`.github/workflows/deploy-preview.yml:12`] `types: [labeled, synchronize, reopened]`

## Dev servers and test data

See [00_development.md](docs/operations/00_development.md) for setup, the checks CI runs, and test sites. Agent-specific rules:

- **Production deploys itself.** Every merge to `main` runs `deploy-production.yml` (no staging, no approval, no manual gate); do not run `wrangler deploy` yourself. Because a merge ships at once, a migration must be rollback-safe (expand first, contract in a later release); the `Migrations` job in `Check` enforces it. Watch errors after the deploy and fix forward, or merge a revert ([release runbook](docs/operations/03_release.md)).
- **Test on a preview.** To try a change against Cloudflare, label the PR `preview`: it deploys a disposable `pr<number>` site on workers.dev, and closing the PR or removing the label deletes it ([development runbook](docs/operations/00_development.md#test-sites)).
- **Process lifecycle:** Start dev servers, and builds from your own shell so they exit with your session—never detach with `systemd-run`, `nohup`, `setsid`, or `tmux` unless asked. Stop background tasks with your harness's own stop.
- **Secrets:** local Worker settings go in `workers/api/.dev.vars`, which git ignores. Never paste a key or token into code, tests, logs or a PR.
- **Extra checkouts:** Put `git worktree add` next to this worktree, not in `/tmp`, and remove it when done.

## Verifying

- Before you push, run `cargo fmt --check`, `cargo clippy -p <crate> --all-targets -- -D warnings`, and `cargo test -p <crate>` for each crate you touched. **Do not run workspace-wide checks** (`cargo clippy --workspace`, `cargo test --workspace`) unless asked—CI owns the full suite.
- Iterate with `cargo test -p <crate> <name>` for one test and `cargo check -p <crate>` for the type check.
- Proof of a fix is not automatically a permanent test: commit a new test only when it clears the keep bar in [15_testing.md](docs/internals/15_testing.md) (zero new tests is valid, and almost never add a new standalone test file for a single bug fix). Follow [15_testing.md](docs/internals/15_testing.md).
- Give user-visible API changes one integrated pass in a real client: `test-api` (primary agent only; subagents do not launch dev servers). Inspect the rendered result and walk the flow as a user using the feature—checking layout, visual hierarchy, and ergonomics—and fix anything rough until you are satisfied before handing back. Report the request IDs and responses you checked, and the test-site run if one ran.

## Pull requests

- Never make a PR unless the developer explicitly asks you to do so.
- Conventional commit titles, plain language: `fix(jobs): retry a failed track transfer once`.
- Body: the problem in a sentence or two, then how you fixed it. In Verification, list your proof (including ephemeral repro output or captures); `Tests kept: none` is normal when a fix does not clear the keep bar. End with the model and harness that did the work.
- UI changes need before/after images; motion or timing needs a short video. Upload PR evidence to GitHub—never commit PR-only screenshots or assets.
- One request is one PR. Split only when asked. Outside contributions follow [CONTRIBUTING.md](CONTRIBUTING.md#one-problem).
- When babysitting: watch the PR with your forge tooling and end your turn. Do not poll or sleep. Verify each bot finding against the source, fix real ones, dismiss false positives with a written reason. Stay quiet when nothing is new; stop when bots are green on the latest commit.

## Documentation

Most code changes do not need an internal documentation change. Agents can read the code.

- `docs/internals/` is for architectural decisions and their reasons, constraints that span components, and implementation traps that are hard to discover from the source. Before adding a paragraph, ask what a maintainer would get wrong without it. If reading the relevant code answers the question, leave it out.
- Do not document every feature, enumerate fields, methods, constants, timeouts, or migration numbers, narrate control flow, maintain file catalogs, or append PR summaries. Anything that can drift will drift; types, tests, and code already record the implementation. The glossary defines shared vocabulary; it is not a feature index.
- A local reason the code can't show goes in a short nearby code comment. Use an internal doc when the reasoning crosses boundaries or needs context the code cannot carry well. Link to the relevant source instead of copying it.
- When a documented decision or constraint changes, rewrite or remove the affected text. Do not append another account of the new behavior. A new internal page needs a distinct, durable reason to exist.
- `docs/user/` helps users accomplish tasks in the shipped product's voice, without implementation details or contributor tooling. Focus on what a feature does, how to start, and anything unintuitive—not descriptions of buttons, layouts, or UI tweaks.
- `docs/operations/` holds maintainer setup, release, and debugging runbooks. Keep end-user server instructions in `docs/user/`.

## Plans and work artifacts

- Do not commit implementation plans, research notes, or agent scratch files (keep temporary material outside the worktree).
- Track active maintainer work in its GitHub issue or project item; external proposals belong in Ideas discussions. A merged PR is the implementation record.

## Where code lives

- `crates/core` (`catalog-core`): pure catalog primitives with no I/O: upstream response shapes and normalisation (`catalog/`), matching, credential parsing, link resolution, job policy, signing and the ledger model (`jobs/`), FLAC/ID3 tagging (`tagger/`). Host tests live in `crates/core/tests`; `examples/tag_conformance.rs` feeds the audio conformance check.
- `workers/api` (`catalog-api-worker`): the Cloudflare Worker. Start at `src/lib.rs` and `src/routes.rs`; keys and the key registry in `src/keys/`, download jobs in `src/jobs/`, cost reporting in `src/cost/`, the smoke canary in `src/canary.rs`. `wrangler.toml` holds every deployment identifier. `openapi.json` is the hand-written API contract (served at `/v1/openapi.json`; `src/openapi/drift.rs` keeps it honest). The `load-fixtures` feature swaps outbound calls for fixtures and is only for the fixture load test.
- `.github/scripts`: deploy and test-site tooling (`deploy-worker.py`, `test_site_sweep.py`, `release_key_policies.py`, `pqc_check.py`, `tag_conformance.py`) with unit tests in `.github/scripts/tests`.
- `ops/launch-alerts`: the operations-host timer and `check.py` that read Cloudflare launch metrics ([runbook](docs/operations/04_launch-alerts.md)).
- `scripts/`: `cost-readback.py` prints daily cost reports from Analytics Engine ([runbook](docs/operations/06_cost-metrics.md)), plus the blueprint's worktree setup and changed-file checks.

### Internal docs by area

Read the matching doc before changing code in that area; code review enforces them.

| Area | Read first |
| ---- | ---------- |
| Architecture | [00_glossary.md](docs/internals/00_glossary.md), [01_architecture.md](docs/internals/01_architecture.md) |
| Testing | [15_testing.md](docs/internals/15_testing.md) |
| Keys and access | [08_key-rotation.md](docs/operations/08_key-rotation.md) |
| Cost | [06_cost-metrics.md](docs/operations/06_cost-metrics.md) |
| Deploys and releases | [03_release.md](docs/operations/03_release.md), [00_development.md](docs/operations/00_development.md#test-sites) |

## Taste

- Complexity belongs in `crates/core`, which is pure and tested on the host. The Worker only wires the core to Cloudflare and stays thin.
- Inferred types over annotations. `unwrap()` and `unsafe` are the enemy.
- Default to no comment. Write one only for a constraint, external quirk, or invariant the code can't show (1–4 lines max; reviewers enforce this).
- Security matters, but do not over-index on dev-mode or maintainer-only features. Read [SECURITY.md](SECURITY.md) before auditing or triaging reports.
- If a rule here fights the task in front of you, say so loudly and get a human sign-off before breaking it.
